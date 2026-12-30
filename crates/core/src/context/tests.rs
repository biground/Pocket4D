//! Phase 1 unit tests for WO-160 (`T-01`, `T-02`, `T-07`, `T-08`, `T-09`, `T-15a`, `T-15b` core, `T-18`).

use std::sync::{Arc, Barrier};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::json;

use crate::context::prefix::materialize_pi_prefix_file;
use crate::context::skill::ensure_managed_delegation_skill_with_previous;
use crate::context::{
    CONTEXT_TEMPLATE_VERSION, ComposerPasteDecision, FactBlockRenderOutcome, FactKind,
    FactScopeKind, FrozenPrefixError, FrozenPrefixInput, MAX_FROZEN_PREFIX_BYTES,
    MAX_PINNED_FACTS_BYTES, MAX_PROJECT_CONVENTIONS_BYTES, MAX_STATIC_SOFTWARE_BYTES,
    PiContextSidecarPayload, STATIC_SOFTWARE_PREFIX, SecretKind, SecretPatternScanner,
    SecretSurface, SkillInstallStatus, classify_composer_paste, compute_canonical_prefix,
    current_skill_sha256, ensure_managed_delegation_skill, ensure_no_host_session_token,
    ensure_no_managed_secret, ensure_no_managed_secret_with_live_tokens,
    managed_delegation_skill_path, publish_pi_sidecar_after_tx, render_dynamic_context_block,
};
use crate::control::pipe::{
    PipeControlRequest, SessionCredentialRegistry, handle_pipe_request_line,
};
use crate::control::{ControlClient, SessionControlCommand};
use crate::harness::agy::AgyClient;
use crate::model::{HarnessKind, SubmitOrigin};
use crate::peer::sha256_hex;
use crate::schedule::{
    ScheduleEndpointFile, schedule_endpoint_path_for_db, write_schedule_endpoint_file,
};
use crate::store::schema::{CURRENT_SCHEMA_VERSION, apply_migration_023_in_tx, apply_pragmas};
use crate::store::{
    AgyBillingProvenance, ContextDeliveryStatus, ContextObservabilityMode, StoreError,
    WorkbenchDb, resolve_default_data_dir_candidates_with_override, unix_epoch_ms,
};

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "p4d-wo160-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

/// Seeds a minimal v22 SQLite database on disk (including an existing Agy thread with a native
/// session ID) so `WorkbenchDb::open` exercises the full v22 -> v23 upgrade path.
fn seed_v22_db_on_disk(db_path: &std::path::Path, now_ms: i64) {
    let mut conn = Connection::open(db_path).expect("open raw sqlite for v22 seed");
    apply_pragmas(&conn).expect("apply pragmas");
    // Run full migrations up to current, then downgrade schema_migrations to v22 and drop v23 tables
    // so we have an authentic v22 DB layout with all v1..v22 tables & columns.
    crate::store::schema::migrate(&mut conn, now_ms).expect("bootstrap base schema");
    conn.execute_batch(
        "DROP TABLE IF EXISTS context_proposals;
         DROP TABLE IF EXISTS delegation_verifications;
         DROP TABLE IF EXISTS delegation_briefs;
         DROP TABLE IF EXISTS project_credential_guides;
         DROP TABLE IF EXISTS project_context_profiles;
         DROP TABLE IF EXISTS fact_delivery_receipts;
         DROP TABLE IF EXISTS pinned_facts;
         DROP TABLE IF EXISTS thread_compaction_events;
         DROP TABLE IF EXISTS thread_context_states;
         DROP TABLE IF EXISTS session_prompt_prefixes;
         DELETE FROM schema_migrations WHERE version >= 23;",
    )
    .expect("reset DB to v22 state");

    conn.execute(
        "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
         VALUES ('ws-v22', 'LegacyProj', '/tmp/legacy-proj', 'LP', ?1, 'allow')",
        params![now_ms],
    )
    .expect("seed v22 project");
    conn.execute(
        "INSERT INTO threads (
            id, project_id, title, harness, native_session_id, status_kind,
            created_at_ms, updated_at_ms
         ) VALUES (
            'thr-legacy-agy', 'ws-v22', 'Old Agy Session', 'agy', 'agy-old-sid-99', 'idle',
            ?1, ?1
         )",
        params![now_ms],
    )
    .expect("seed legacy agy thread");
    conn.execute(
        "INSERT INTO threads (
            id, project_id, title, harness, native_session_id, status_kind,
            created_at_ms, updated_at_ms
         ) VALUES (
            'thr-new-agy-no-sid', 'ws-v22', 'Draft Agy', 'agy', NULL, 'idle',
            ?1, ?1
         )",
        params![now_ms],
    )
    .expect("seed draft agy thread without sid");
}

#[test]
fn wo160_schema_v23_migration_concurrency_batch_backup_and_legacy_isolation() {
    let root = unique_temp_dir("t01-schema-v23");
    let now = unix_epoch_ms();

    let pre_backup_marker = format!(".pre-v{CURRENT_SCHEMA_VERSION}.");

    // 1. Brand-new empty DB initializes directly to current schema with NO pre-migration backup files created.
    let fresh_dir = root.join("fresh");
    let fresh_db_path = fresh_dir.join("workbench.db");
    {
        let db = WorkbenchDb::open(&fresh_db_path).expect("open brand-new empty DB");
        assert_eq!(db.schema_version(), CURRENT_SCHEMA_VERSION);
        assert!(CURRENT_SCHEMA_VERSION >= 23);
    }
    let fresh_backups: Vec<_> = std::fs::read_dir(&fresh_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(&pre_backup_marker))
        .collect();
    assert!(
        fresh_backups.is_empty(),
        "brand-new empty DB must skip legacy pre-migration backup, found: {fresh_backups:?}"
    );

    // 2. Legacy v22 desktop running (`schedule-endpoint.json` with alive PID & missing schema_version)
    //    MUST block `WorkbenchDb::open` with `StoreError::LegacyInstanceRunning` and leave DB at v22.
    let legacy_dir = root.join("legacy-live");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_db_path = legacy_dir.join("workbench.db");
    seed_v22_db_on_disk(&legacy_db_path, now);
    let ep_path = schedule_endpoint_path_for_db(&legacy_db_path);
    write_schedule_endpoint_file(
        &ep_path,
        &ScheduleEndpointFile {
            pid: std::process::id(),
            pipe_name: r"\\.\pipe\fake-v22-desktop".to_string(),
            token: "a".repeat(64),
            db_path: legacy_db_path.to_string_lossy().into_owned(),
            started_at_ms: now,
            schema_version: None, // Simulates legacy v22 desktop binary
        },
    )
    .expect("write legacy v22 endpoint");

    match WorkbenchDb::open(&legacy_db_path) {
        Err(StoreError::LegacyInstanceRunning(msg)) => {
            assert!(
                msg.contains("旧版"),
                "expected legacy instance error message, got: {msg}"
            );
        }
        Ok(_) => panic!("WorkbenchDb::open MUST fail when a legacy v22 desktop instance is alive"),
        Err(other) => panic!("expected LegacyInstanceRunning, got: {other:?}"),
    }
    // Verify DB is still untouched at v22.
    {
        let raw = Connection::open(&legacy_db_path).unwrap();
        let ver: i64 = raw
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 22, "aborted upgrade must keep DB at v22");
    }

    // 3. Remove legacy endpoint -> concurrent `WorkbenchDb::open` threads serialize cleanly via
    //    `.migrate.lock`, produce a verified `.pre-v23.<ms>.<sha8>.bak` + `.meta.json`, backfill
    //    legacy Agy provenance, and enforce `pinned_facts` mutual-exclusion CHECK constraint.
    std::fs::remove_file(&ep_path).unwrap();
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for _ in 0..3 {
        let p = legacy_db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            let db = WorkbenchDb::open(&p).expect("concurrent open v22 -> v23");
            assert_eq!(db.schema_version(), CURRENT_SCHEMA_VERSION);
        }));
    }
    for h in handles {
        h.join().expect("concurrent opener thread panicked");
    }

    let bak_files: Vec<_> = std::fs::read_dir(&legacy_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(&pre_backup_marker) && name.ends_with(".bak"))
        .collect();
    assert_eq!(
        bak_files.len(),
        1,
        "concurrent upgrade must produce exactly 1 verified batch backup, got: {bak_files:?}"
    );
    let meta_path = legacy_dir.join(format!("{}.meta.json", bak_files[0]));
    assert!(meta_path.is_file(), "backup .meta.json sidecar must exist");

    // Verify conservative Agy backfill and idempotent re-run of `apply_migration_023_in_tx`.
    {
        let mut db = WorkbenchDb::open(&legacy_db_path).expect("reopen upgraded v23 DB");
        let legacy_ctx = db
            .get_thread_context_state("thr-legacy-agy")
            .expect("query legacy agy ctx")
            .expect("legacy agy thread with native_session_id must be backfilled");
        assert_eq!(
            legacy_ctx.agy_billing_provenance,
            AgyBillingProvenance::LegacyCustomPromptUnknown
        );
        assert_eq!(
            legacy_ctx.observability_mode,
            ContextObservabilityMode::ManualOnly
        );
        assert_eq!(legacy_ctx.delivery_status, ContextDeliveryStatus::Unknown);
        assert!(
            db.get_thread_context_state("thr-new-agy-no-sid")
                .unwrap()
                .is_none(),
            "Agy thread without native_session_id must NOT be backfilled as legacy"
        );

        // Idempotency: applying migration 023 again inside a tx succeeds cleanly.
        {
            let tx = db.conn_mut().transaction().unwrap();
            apply_migration_023_in_tx(&tx).expect("migration 023 must be idempotent");
            tx.commit().unwrap();
        }

        // `pinned_facts` mutual-exclusion CHECK constraint rejects both-set and both-null rows.
        let both_set = db.conn().execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, status, created_at_ms, updated_at_ms
             ) VALUES ('f-bad-1', 'thread', 'thr-legacy-agy', 'ws-v22', 1, 'task_constraint', 'x', 1, 'active', 1, 1)",
            [],
        );
        assert!(both_set.is_err(), "pinned_facts CHECK must reject both thread_id and project_id");
        let both_null = db.conn().execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, status, created_at_ms, updated_at_ms
             ) VALUES ('f-bad-2', 'project', NULL, NULL, 1, 'task_constraint', 'x', 1, 'active', 1, 1)",
            [],
        );
        assert!(both_null.is_err(), "pinned_facts CHECK must reject null project_id for project scope");
    }

    // 4. Second upgrade batch (simulating restore from v22 + re-upgrade) creates a distinct backup
    //    and NEVER reuses or overwrites the first batch backup.
    {
        let raw = Connection::open(&legacy_db_path).unwrap();
        raw.execute("DELETE FROM schema_migrations WHERE version >= 23", [])
            .unwrap();
    }
    let _db_again = WorkbenchDb::open(&legacy_db_path).expect("re-upgrade creates second batch backup");
    let bak_files_after: Vec<_> = std::fs::read_dir(&legacy_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(&pre_backup_marker) && name.ends_with(".bak"))
        .collect();
    assert_eq!(
        bak_files_after.len(),
        2,
        "second upgrade batch must create a distinct backup file, got: {bak_files_after:?}"
    );

    // 5. Forward version guard: future database (CURRENT_SCHEMA_VERSION + 1) is rejected on open & open_readonly.
    let future_ver = CURRENT_SCHEMA_VERSION + 1;
    let future_db_path = root.join(format!("future-v{future_ver}.db"));
    {
        let db = WorkbenchDb::open(&future_db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO schema_migrations (version, name, applied_at_ms) VALUES (?1, ?2, ?3)",
                params![future_ver, format!("{future_ver:03}_future"), now],
            )
            .unwrap();
    }
    assert!(
        WorkbenchDb::open(&future_db_path).is_err(),
        "binary must reject future v{future_ver} database on open"
    );
    assert!(
        WorkbenchDb::open_readonly(&future_db_path).is_err(),
        "binary must reject future v{future_ver} database on open_readonly"
    );

    // 6. Control pipe bidirectional schema version negotiation (HTTP 426 on missing/mismatched version).
    let (ctrl_tx, _ctrl_rx) = flume::bounded(4);
    let ctrl = ControlClient::new(ctrl_tx);
    let creds = SessionCredentialRegistry::new();
    let issued = creds.issue("thr-1", HarnessKind::Codex, None).unwrap();

    let legacy_frame = serde_json::to_string(&PipeControlRequest {
        token: issued.token.clone(),
        command: SessionControlCommand::ThreadStatus,
        request_id: None,
        args: json!({}),
        client_schema_version: None,
    })
    .unwrap();
    let resp_missing = handle_pipe_request_line(&legacy_frame, &creds, &ctrl);
    assert!(!resp_missing.ok);
    assert_eq!(resp_missing.status_code, 426);
    assert_eq!(
        resp_missing.error.as_deref(),
        Some("schema_version_mismatch")
    );

    let wrong_ver_frame = serde_json::to_string(&PipeControlRequest {
        token: issued.token,
        command: SessionControlCommand::ThreadStatus,
        request_id: None,
        args: json!({}),
        client_schema_version: Some(22),
    })
    .unwrap();
    let resp_v22 = handle_pipe_request_line(&wrong_ver_frame, &creds, &ctrl);
    assert_eq!(resp_v22.status_code, 426);
    assert_eq!(
        resp_v22.data.as_ref().and_then(|d| d["server_schema_version"].as_i64()),
        Some(CURRENT_SCHEMA_VERSION)
    );

    // 7. Real `P4D_DATA_DIR` override support in `resolve_default_data_dir_candidates_with_override`.
    let custom_dir = root.join("isolated-p4d-data");
    let (primary, legacy) =
        resolve_default_data_dir_candidates_with_override(Some(custom_dir.as_os_str()));
    assert_eq!(primary, custom_dir);
    assert!(
        legacy.is_empty(),
        "explicit P4D_DATA_DIR must disable legacy user data dir fallback"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo160_agy_wire_guard_rejects_system_prompt_append_and_top_level_system_prompt() {
    use std::io::{BufRead, BufReader, Write};
    use std::sync::Mutex;

    // 1. Direct protocol guard tests covering all forbidden shapes (including empty string / empty obj).
    let mut clean = serde_json::Map::new();
    clean.insert("cwd".into(), json!("/tmp/repo"));
    clean.insert("mcpServers".into(), json!([]));
    assert!(
        AgyClient::assert_agy_open_params_free_of_custom_system_prompt("session/new", &clean)
            .is_ok()
    );

    let forbidden_cases = [
        json!({ "cwd": "/tmp", "systemPrompt": "hi" }),
        json!({ "cwd": "/tmp", "systemPrompt": "" }),
        json!({ "cwd": "/tmp", "system_prompt": {} }),
        json!({ "cwd": "/tmp", "_meta": { "antigravity": { "systemPrompt": { "append": "hi" } } } }),
        json!({ "cwd": "/tmp", "_meta": { "antigravity": { "systemPrompt": {} } } }),
        json!({ "cwd": "/tmp", "_meta": { "antigravity": { "systemPrompt": "" } } }),
        json!({ "cwd": "/tmp", "_meta": { "systemPrompt": "hi" } }),
    ];
    for case in forbidden_cases {
        let obj = case.as_object().unwrap();
        assert!(
            AgyClient::assert_agy_open_params_free_of_custom_system_prompt("session/new", obj)
                .is_err(),
            "wire guard MUST reject custom system prompt payload: {case}"
        );
    }

    // 2. Live wire verification across session/new, session/load, and session/fork over pipes.
    let (c2s_read, c2s_write) = std::io::pipe().unwrap();
    let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let seen_srv = Arc::clone(&seen);

    let srv = std::thread::spawn(move || {
        let mut br = BufReader::new(c2s_read);
        let mut line = String::new();
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
            seen_srv.lock().unwrap().push(msg.clone());
            let id = msg["id"].clone();
            let method = msg["method"].as_str().unwrap_or("");
            let reply = match method {
                "initialize" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": { "loadSession": true, "sessionCapabilities": { "fork": {} } }
                    }
                }),
                "session/new" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "agy-clean-1" }
                }),
                "session/load" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "agy-clean-1" }
                }),
                "session/fork" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "sessionId": "agy-clean-fork-2" }
                }),
                _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            };
            let s = format!("{reply}\n");
            let _ = s2c_write.write_all(s.as_bytes());
            let _ = s2c_write.flush();
            line.clear();
        }
    });

    let client = AgyClient::from_io(s2c_read, c2s_write);
    client.initialize().expect("initialize");
    let opened = client.session_new("/tmp/repo", &[]).expect("session/new");
    assert_eq!(opened.session_id, "agy-clean-1");
    let loaded = client
        .session_load("agy-clean-1", "/tmp/repo", &[])
        .expect("session/load");
    assert_eq!(loaded.session_id, "agy-clean-1");
    let forked = client
        .session_fork("agy-clean-1", "/tmp/repo", Some("m-1"), &[])
        .expect("session/fork");
    assert_eq!(forked.session_id, "agy-clean-fork-2");

    drop(client);
    let _ = srv.join();

    let frames = seen.lock().unwrap();
    for method in ["session/new", "session/load", "session/fork"] {
        let frame = frames
            .iter()
            .find(|f| f["method"] == method)
            .unwrap_or_else(|| panic!("expected {method} frame"));
        assert!(
            frame.pointer("/params/_meta/antigravity/systemPrompt").is_none()
                && frame.pointer("/params/systemPrompt").is_none(),
            "{method} MUST emit zero custom systemPrompt fields: {frame}"
        );
    }
}

#[test]
fn wo160_prefix_store_canonical_hash_and_mutable_policies_excluded_from_freeze() {
    assert!(
        STATIC_SOFTWARE_PREFIX.len() <= MAX_STATIC_SOFTWARE_BYTES,
        "static software section {} B exceeds {} B",
        STATIC_SOFTWARE_PREFIX.len(),
        MAX_STATIC_SOFTWARE_BYTES
    );

    let input_a = FrozenPrefixInput {
        harness: HarnessKind::Codex,
        template_version: CONTEXT_TEMPLATE_VERSION,
        project_conventions: Some("Use snake_case and keep PRs focused.".into()),
        worktree_forbid_dirs: vec!["/repo/unity-b".into(), "/repo/unity-a".into()],
    };
    let input_b = FrozenPrefixInput {
        harness: HarnessKind::Codex,
        template_version: CONTEXT_TEMPLATE_VERSION,
        project_conventions: Some("Use snake_case and keep PRs focused.".into()),
        // Different order + duplicate -> must canonicalize to exact same hash.
        worktree_forbid_dirs: vec![
            "/repo/unity-a".into(),
            "/repo/unity-b".into(),
            "/repo/unity-a".into(),
        ],
    };
    let rec_a = compute_canonical_prefix(&input_a).expect("canonical prefix a");
    let rec_b = compute_canonical_prefix(&input_b).expect("canonical prefix b");
    assert_eq!(rec_a.prefix_hash, rec_b.prefix_hash);
    assert_eq!(rec_a.content, rec_b.content);
    assert!(rec_a.byte_len <= MAX_FROZEN_PREFIX_BYTES);

    // Oversized project conventions (> 2048 B) fail closed with SectionOverflow.
    let huge_conv = "x".repeat(MAX_PROJECT_CONVENTIONS_BYTES + 10);
    let overflow_err = compute_canonical_prefix(&FrozenPrefixInput {
        harness: HarnessKind::Pi,
        template_version: CONTEXT_TEMPLATE_VERSION,
        project_conventions: Some(huge_conv),
        worktree_forbid_dirs: Vec::new(),
    })
    .expect_err("oversized project conventions must fail");
    assert!(matches!(
        overflow_err,
        FrozenPrefixError::SectionOverflow {
            section: "project_conventions",
            ..
        }
    ));

    // Materialize Pi prefix file & verify SQLite roundtrip.
    let dir = unique_temp_dir("t07-prefix");
    let pi_rec = compute_canonical_prefix(&FrozenPrefixInput {
        harness: HarnessKind::Pi,
        template_version: CONTEXT_TEMPLATE_VERSION,
        project_conventions: Some("Always run rustfmt.".into()),
        worktree_forbid_dirs: Vec::new(),
    })
    .unwrap();
    let file_path = materialize_pi_prefix_file(&dir, &pi_rec.prefix_hash, &pi_rec.content)
        .expect("materialize pi prefix file");
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), pi_rec.content);

    let mut db = WorkbenchDb::open_in_memory().unwrap();
    db.upsert_prompt_prefix(&pi_rec, unix_epoch_ms()).unwrap();
    assert_eq!(
        db.get_prompt_prefix(&pi_rec.prefix_hash).unwrap().as_ref(),
        Some(&pi_rec)
    );
    // Mutable credential guides & revocations are structurally absent from FrozenPrefixInput.
    assert!(!pi_rec.content.contains("凭证用途指引"));
    assert!(!pi_rec.content.contains("固定事实"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo160_managed_skill_installer_single_dir_digests_and_user_conflict_preserve() {
    let root = unique_temp_dir("t08-skill");
    let skill_root = root.join(".agents").join("skills");
    let expected_path = managed_delegation_skill_path(&skill_root);

    // 1. Fresh install -> Installed.
    let st1 = ensure_managed_delegation_skill(&skill_root).expect("fresh install");
    assert_eq!(st1, SkillInstallStatus::Installed(expected_path.clone()));
    assert!(expected_path.is_file());

    // 2. Second call -> Current.
    let st2 = ensure_managed_delegation_skill(&skill_root).expect("idempotent current");
    assert_eq!(st2, SkillInstallStatus::Current(expected_path.clone()));

    // 3. Previous managed digest -> Updated atomically.
    let old_managed = "---\nname: p4d-delegation\n---\nold managed version\n";
    let old_digest = sha256_hex(old_managed.as_bytes());
    std::fs::write(&expected_path, old_managed).unwrap();
    let st3 = ensure_managed_delegation_skill_with_previous(&skill_root, &[&old_digest])
        .expect("update from known previous digest");
    assert_eq!(st3, SkillInstallStatus::Updated(expected_path.clone()));
    assert_eq!(
        sha256_hex(&std::fs::read(&expected_path).unwrap()),
        current_skill_sha256()
    );

    // 4. User custom edits -> Conflict, NEVER overwritten!
    let custom_content = "# My Custom Skill\nDo not touch me!\n";
    let custom_digest = sha256_hex(custom_content.as_bytes());
    std::fs::write(&expected_path, custom_content).unwrap();
    let st4 = ensure_managed_delegation_skill(&skill_root).expect("conflict check");
    assert_eq!(
        st4,
        SkillInstallStatus::Conflict {
            path: expected_path.clone(),
            existing_sha256: custom_digest,
        }
    );
    assert_eq!(
        std::fs::read_to_string(&expected_path).unwrap(),
        custom_content,
        "user-modified SKILL.md MUST NEVER be overwritten"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo160_pinned_facts_final_rendered_budget_overflow_and_revocation_never_blocked() {
    let now = unix_epoch_ms();
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let proj = db.open_or_create_project("/tmp/wo160-t09", now).unwrap();
    let (thread, _, _) = db
        .submit_prompt(
            &proj.id,
            None,
            "init",
            HarnessKind::Codex,
            None,
            None,
            &SubmitOrigin::default(),
            now,
        )
        .unwrap();

    // Fill active facts right up to just under 4096 B final rendered UTF-8 bytes.
    let f1 = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thread.id),
            None,
            FactKind::UserVerbatim,
            &"A".repeat(1800),
            None,
            None,
            now + 1,
        )
        .unwrap();
    let f2 = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thread.id),
            None,
            FactKind::TaskConstraint,
            &"B".repeat(1800),
            None,
            None,
            now + 2,
        )
        .unwrap();

    let set_fit = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    match render_dynamic_context_block(&set_fit, MAX_PINNED_FACTS_BYTES) {
        FactBlockRenderOutcome::Rendered { byte_len, fact_ids, .. } => {
            assert!(byte_len <= MAX_PINNED_FACTS_BYTES);
            assert_eq!(fact_ids, vec![f1.fact_id.clone(), f2.fact_id.clone()]);
        }
        other => panic!("expected Rendered within 4096 B, got {other:?}"),
    }

    // P1-06: Adding a 3rd fact pushing final rendered bytes > 4096 B is rejected at write time
    // inside `add_pinned_fact` transaction (rolling back cleanly without truncating).
    let f3_err = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thread.id),
            None,
            FactKind::AcceptanceCriteria,
            &"C".repeat(600),
            None,
            None,
            now + 3,
        )
        .expect_err("write-time 4096 B budget gate must reject overflowing add_pinned_fact");
    assert!(
        f3_err.to_string().contains("超出上限"),
        "unexpected write-time overflow error: {f3_err}"
    );

    // Seed a legacy/direct-SQL overflowing fact row to verify the renderer returns Overflow
    // (never silently truncates) and that `revoke_pinned_fact` is NEVER blocked by budget!
    let f3_id = "fact-legacy-overflow-3".to_string();
    let f3_body = "C".repeat(600);
    db.conn()
        .execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms
             ) VALUES (?1, 'thread', ?2, NULL, 1, 'acceptance_criteria', ?3, ?4, NULL, NULL, 'active', NULL, ?5, ?5)",
            rusqlite::params![&f3_id, &thread.id, &f3_body, f3_body.len() as i64, now + 3],
        )
        .unwrap();
    let set_over = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    match render_dynamic_context_block(&set_over, MAX_PINNED_FACTS_BYTES) {
        FactBlockRenderOutcome::Overflow {
            actual_bytes,
            max_bytes,
            over_by_bytes,
        } => {
            assert_eq!(max_bytes, MAX_PINNED_FACTS_BYTES);
            assert!(actual_bytes > max_bytes);
            assert_eq!(over_by_bytes, actual_bytes - max_bytes);
        }
        other => panic!("expected Overflow without silent truncation, got {other:?}"),
    }

    // Revoking f3 succeeds even when set was over/at budget and brings rendered set back within 4096 B!
    db.revoke_pinned_fact(&f3_id, now + 4)
        .expect("revocation must never fail due to budget");
    let set_after_revoke = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    match render_dynamic_context_block(&set_after_revoke, MAX_PINNED_FACTS_BYTES) {
        FactBlockRenderOutcome::Rendered { text, byte_len, .. } => {
            assert!(byte_len <= MAX_PINNED_FACTS_BYTES);
            assert!(text.contains(&"A".repeat(1800)), "active fact f1 must remain intact");
            assert!(text.contains(&"B".repeat(1800)), "active fact f2 must remain intact");
            assert!(!text.contains(&"C".repeat(600)), "revoked fact body must not be echoed");
        }
        other => panic!("expected Rendered after revoking overflow fact, got {other:?}"),
    }
}

#[test]
fn wo160_secret_scanner_blocks_all_core_surfaces_and_isolates_host_tokens() {
    let live_host_tok = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let fake_openai = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWxYz1234567890";
    let fake_github = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
    let fake_aws = "AKIAIOSFODNN7EXAMPLE";
    let fake_pem = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIB\n-----END PRIVATE KEY-----";
    let fake_jwt = "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
    let fake_host_assign = "P4D_SESSION_TOKEN=deadbeefdeadbeefdeadbeefdeadbeef";

    let scanner = SecretPatternScanner::with_live_host_tokens([live_host_tok]);

    // 1. Live active host token & assignment are classified as HostSessionControlToken across every surface.
    for surface in [
        SecretSurface::PinnedFact,
        SecretSurface::ProjectConventions,
        SecretSurface::CredentialGuide,
        SecretSurface::DelegationBrief,
        SecretSurface::ScheduledTask,
        SecretSurface::FrozenPrefix,
        SecretSurface::PiSidecar,
        SecretSurface::HandoffPreview,
        SecretSurface::DiagnosticLog,
    ] {
        let err_live = scanner
            .ensure_clean(&format!("leak {live_host_tok}"), surface)
            .expect_err("live host token must be blocked");
        assert!(err_live.is_host_token_block());
        assert!(ensure_no_host_session_token(fake_host_assign, surface, &[]).is_err());
        assert!(ensure_no_managed_secret(fake_openai, surface).is_err());
        assert!(ensure_no_managed_secret(fake_github, surface).is_err());
        assert!(ensure_no_managed_secret(fake_aws, surface).is_err());
        assert!(ensure_no_managed_secret(fake_pem, surface).is_err());
        assert!(ensure_no_managed_secret(fake_jwt, surface).is_err());
    }

    // 2. Store-level enforcement on pinned_facts, project conventions, credential guides, and Pi sidecar.
    let now = unix_epoch_ms();
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let proj = db.open_or_create_project("/tmp/wo160-t15a", now).unwrap();
    let (thread, _, _) = db
        .submit_prompt(
            &proj.id,
            None,
            "init",
            HarnessKind::Codex,
            None,
            None,
            &SubmitOrigin::default(),
            now,
        )
        .unwrap();

    assert!(
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thread.id),
            None,
            FactKind::TaskConstraint,
            &format!("use key {fake_openai}"),
            None,
            None,
            now + 1,
        )
        .is_err()
    );
    assert!(
        db.upsert_project_conventions(&proj.id, &format!("token: {fake_github}"), now + 2)
            .is_err()
    );
    assert!(
        db.upsert_project_credential_guide(
            &proj.id,
            "gh-bot",
            "CI release",
            &["read".into()],
            &format!("pass {fake_aws}"),
            true,
            now + 3,
        )
        .is_err()
    );
    let sidecar_dir = unique_temp_dir("t15a-sidecar");
    let bad_sidecar = PiContextSidecarPayload {
        schema_version: 2,
        invalidated: false,
        thread_id: thread.id.clone(),
        project_id: proj.id.clone(),
        native_epoch: 1,
        native_session_id: Some("pi-1".into()),
        branch_leaf_hint: None,
        thread_facts_revision: 1,
        project_facts_revision: 0,
        project_profile_revision: 0,
        effective_digest: "abc".into(),
        revoked_all: false,
        recovery_block: format!("secret={fake_openai}"),
        updated_at_ms: now,
    };
    assert!(publish_pi_sidecar_after_tx(&sidecar_dir, &bad_sidecar).is_err());
    let _ = std::fs::remove_dir_all(&sidecar_dir);

    // 3. Composer paste classification (`T-15b` core decision):
    //    - Clean text -> AllowClean
    //    - Third-party key -> WarnThirdParty (3 actions)
    //    - Host session token -> HardBlockHostToken (no bypass!)
    assert_eq!(
        classify_composer_paste("Please refactor the parser module.", &[live_host_tok]),
        ComposerPasteDecision::AllowClean
    );
    match classify_composer_paste(&format!("API_KEY={fake_openai}"), &[live_host_tok]) {
        ComposerPasteDecision::WarnThirdParty(scan) => {
            assert!(scan.has_third_party_credential());
            assert!(!scan.has_host_session_token());
        }
        other => panic!("expected WarnThirdParty, got {other:?}"),
    }
    match classify_composer_paste(&format!("token={live_host_tok}"), &[live_host_tok]) {
        ComposerPasteDecision::HardBlockHostToken(scan) => {
            assert!(scan.has_host_session_token());
            assert_eq!(scan.findings[0].kind, SecretKind::HostSessionControlToken);
        }
        other => panic!("expected HardBlockHostToken, got {other:?}"),
    }
    assert!(
        ensure_no_managed_secret_with_live_tokens("harmless doc mentioning P4D_SESSION_TOKEN env var", SecretSurface::FrozenPrefix, &[live_host_tok]).is_ok(),
        "mentioning env var name without an actual value must not false-positive"
    );
}

#[test]
fn wo160_effective_fact_set_revision_and_project_propagation() {
    let now = unix_epoch_ms();
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let proj = db.open_or_create_project("/tmp/wo160-t18", now).unwrap();
    let (thread, _, _) = db
        .submit_prompt(
            &proj.id,
            None,
            "init",
            HarnessKind::Codex,
            None,
            None,
            &SubmitOrigin::default(),
            now,
        )
        .unwrap();

    // 1. Add fact A (rev 1), record its effective digest as delivered, then add fact B (also fact rev 1):
    //    monotonic `thread_facts_revision` (1 -> 2) and `effective_digest` MUST invalidate delivery!
    let fact_a = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thread.id),
            None,
            FactKind::TaskConstraint,
            "Keep public API backward compatible.",
            None,
            None,
            now + 1,
        )
        .unwrap();
    let set_1 = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert_eq!(set_1.thread_facts_revision, 1);

    let fact_b = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thread.id),
            None,
            FactKind::AcceptanceCriteria,
            "All unit tests must be deterministic.",
            None,
            None,
            now + 2,
        )
        .unwrap();
    assert_eq!(fact_b.revision, 1);
    let set_2 = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert_eq!(set_2.thread_facts_revision, 2);
    assert_ne!(set_1.effective_digest, set_2.effective_digest);

    // 2. Revoking ALL facts bumps `thread_facts_revision` again and produces `revoked_all == true`
    //    with a non-empty rendered invalidation notice!
    db.revoke_pinned_fact(&fact_a.fact_id, now + 3).unwrap();
    db.revoke_pinned_fact(&fact_b.fact_id, now + 4).unwrap();
    let set_empty = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert!(set_empty.active_facts.is_empty());
    assert!(set_empty.revoked_all);
    assert_eq!(set_empty.thread_facts_revision, 4);
    match render_dynamic_context_block(&set_empty, MAX_PINNED_FACTS_BYTES) {
        FactBlockRenderOutcome::Rendered { text, .. } => {
            assert!(
                text.contains("已清空") || text.contains("已撤销"),
                "empty revoked set must emit explicit invalidation notice, got: {text}"
            );
        }
        other => panic!("expected rendered invalidation notice, got {other:?}"),
    }

    // 3. Project-level fact, convention, and credential guide mutations propagate to thread effective set.
    let before_proj = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    db.add_pinned_fact(
        FactScopeKind::Project,
        None,
        Some(&proj.id),
        FactKind::TaskConstraint,
        "Never commit .env files.",
        None,
        None,
        now + 5,
    )
    .unwrap();
    let after_proj_fact = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert!(after_proj_fact.project_facts_revision > before_proj.project_facts_revision);
    assert_ne!(after_proj_fact.effective_digest, before_proj.effective_digest);

    db.upsert_project_conventions(&proj.id, "Use edition 2024 idioms.", now + 6)
        .unwrap();
    let after_conv = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert!(after_conv.project_profile_revision > after_proj_fact.project_profile_revision);
    assert_ne!(after_conv.effective_digest, after_proj_fact.effective_digest);

    let guide = db
        .upsert_project_credential_guide(
            &proj.id,
            "deploy-bot",
            "Staging deploy only",
            &["staging:deploy".into()],
            "Run deploy script via CI",
            true,
            now + 7,
        )
        .unwrap();
    let after_guide = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert!(after_guide.project_profile_revision > after_conv.project_profile_revision);
    assert_ne!(after_guide.effective_digest, after_conv.effective_digest);

    db.revoke_project_credential_guide(&guide.guide_id, now + 8)
        .unwrap();
    let after_guide_revoke = db
        .compute_effective_context_set_for_thread(&thread.id, Vec::new())
        .unwrap();
    assert!(after_guide_revoke.project_profile_revision > after_guide.project_profile_revision);
    assert_ne!(
        after_guide_revoke.effective_digest,
        after_guide.effective_digest
    );
}
