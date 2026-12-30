//! WO-164 regression unit & integration tests:
//! - Schema v24 migration, additive columns, partial unique indexes, CHECK constraints & idempotency
//! - Fixed approval rule bound to Long-Session Optimization (`<= 320 B`, Agy 1x safe, stop notice, budget preflight)
//! - Event timeline deduplication & supersede semantics (T1..T5, duplicate/conflict/already_active/suppressed)
//! - Cross-scope `topic_key` latest-wins merge & revocation tombstone non-resurrection
//! - Human direct correction in place (`UpdatePinnedFact`, `UpdateProjectCredentialGuide`, Pi sidecar sync)
//! - Codex `context_propose` dynamic tool registration, `readonly_review` & pipe security boundaries,
//!   secret/live-token blocking without echo, rate limiting, and `codex_context_tool_sid` readiness
//! - Gap #2 handoff revision preservation, Gap #3 stale unknown receipt freshness gate, and managed skill upgrade

use std::time::{Duration, Instant};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::context::skill::{
    MANAGED_DELEGATION_SKILL_MD, PREVIOUS_MANAGED_DIGESTS,
    ensure_managed_delegation_skill_with_previous,
};
use crate::context::{
    CONTEXT_APPROVAL_FIXED_RULE_TEXT, CONTEXT_APPROVAL_STOP_NOTICE_TEXT, CapabilityProfile,
    ContextProposalDecision, ContextProposalPayload, ExpectedContextTarget,
    FactBlockRenderOutcome, FactKind, FactScopeKind, FactStatus, MAX_CONTEXT_APPROVAL_RULE_BYTES,
    MAX_PINNED_FACTS_BYTES, MAX_PROPOSALS_PER_WINDOW, PI_SIDECAR_SCHEMA_VERSION,
    PiContextSidecarPayload, PinnedFact, SkillInstallStatus, current_skill_sha256,
    ensure_managed_delegation_skill, managed_delegation_skill_path, publish_pi_sidecar_after_tx,
    read_pi_sidecar, render_dynamic_context_block, resolve_effective_facts,
    strip_managed_context_envelope,
};
use crate::control::pipe::{
    PipeControlRequest, handle_pipe_request_line,
};
use crate::control::SessionControlCommand;
use crate::harness::agy::AgyClient;
use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
use crate::harness::codex::{default_workbench_dynamic_tools, readonly_review_dynamic_tools};
use crate::model::{
    HandoffMode, HandoffTriggerKind, HarnessKind, SubmitOrigin, ThreadRunState,
};
use crate::peer::sha256_hex;
use crate::store::schema::{
    CURRENT_SCHEMA_VERSION, apply_migration_024_in_tx, apply_pragmas,
};
use crate::store::{
    CommitHandoffParams, ConfirmFactReceiptParams, ContextMutationError, FactReceiptState,
    ProposeContextOutcome, ProposeContextParams, ReceiptConfirmOutcome,
    ResolveContextProposalParams, StageFactReceiptParams, WorkbenchDb, unix_epoch_ms,
};

use super::*;

fn temp_wo164_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "p4d-wo164-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create wo164 temp dir");
    dir
}

/// Seeds an authentic v23 SQLite database on disk (without v24 columns/tables) to exercise the
/// real v23 -> v24 upgrade path.
fn seed_v23_db_on_disk(db_path: &std::path::Path, now_ms: i64) {
    let mut conn = Connection::open(db_path).expect("open raw sqlite for v23 seed");
    apply_pragmas(&conn).expect("apply pragmas");
    crate::store::schema::migrate(&mut conn, now_ms).expect("bootstrap schema");
    conn.execute_batch(
        "DROP TABLE IF EXISTS context_proposals;
         DROP INDEX IF EXISTS ux_pinned_facts_active_thread_topic;
         DROP INDEX IF EXISTS ux_pinned_facts_active_project_topic;
         DROP TABLE IF EXISTS project_credential_guides;
         DROP TABLE IF EXISTS pinned_facts;
         DROP TABLE IF EXISTS thread_context_states;
         DELETE FROM schema_migrations WHERE version >= 23;",
    )
    .expect("strip v24 objects");
    {
        let tx = conn.transaction().expect("begin v23 re-apply");
        crate::store::schema::apply_migration_023_in_tx(&tx).expect("re-apply v23");
        tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at_ms)
             VALUES (23, '023_context_rewrite_facts_routes_and_verifications', ?1)",
            params![now_ms],
        )
        .expect("record v23 migration");
        tx.commit().expect("commit v23 seed");
    }
    conn.execute(
        "INSERT INTO projects (id, name, path, short_badge, last_active_at_ms, worktree_policy)
         VALUES ('ws-v23', 'ProjV23', '/tmp/proj-v23', 'PV', ?1, 'allow')",
        params![now_ms],
    )
    .expect("seed v23 project");
    conn.execute(
        "INSERT INTO threads (
            id, project_id, title, harness, native_session_id, status_kind,
            created_at_ms, updated_at_ms
         ) VALUES (
            'thr-v23', 'ws-v23', 'V23 Thread', 'codex', 'codex-legacy-sid', 'idle',
            ?1, ?1
         )",
        params![now_ms],
    )
    .expect("seed v23 thread");
}

#[test]
fn wo164_schema_v24_migration_and_idempotency() {
    let root = temp_wo164_dir("schema-v24");
    let db_path = root.join("workbench.db");
    let now = unix_epoch_ms();
    seed_v23_db_on_disk(&db_path, now);

    // 1. Opening a v23 DB upgrades cleanly to current (>= v24) and produces a verified pre-upgrade backup.
    let mut db = WorkbenchDb::open(&db_path).expect("upgrade v23 -> current");
    assert!(CURRENT_SCHEMA_VERSION >= 24);
    assert_eq!(db.schema_version(), CURRENT_SCHEMA_VERSION);

    let pre_backup_marker = format!(".pre-v{CURRENT_SCHEMA_VERSION}.");
    let bak_count = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            n.contains(&pre_backup_marker) && n.ends_with(".bak")
        })
        .count();
    assert_eq!(
        bak_count, 1,
        "v23 -> current upgrade must create 1 verified pre-upgrade backup"
    );

    // 2. Verify all v24 additive columns exist.
    for (table, col) in [
        ("pinned_facts", "topic_key"),
        ("pinned_facts", "content_seq"),
        ("project_credential_guides", "revision"),
        ("project_credential_guides", "content_seq"),
        ("thread_context_states", "approval_stop_pending"),
        ("thread_context_states", "codex_context_tool_sid"),
    ] {
        let mut stmt = db
            .conn()
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let cols: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            cols.iter().any(|c| c == col),
            "v24 migration missing column {table}.{col}; found {cols:?}"
        );
    }

    // 3. `context_proposals` CHECK constraint forbids `credential_guide` with `suggested_scope='thread'`.
    let bad_cred_scope = db.conn().execute(
        "INSERT INTO context_proposals (
            proposal_id, thread_id, project_id, request_id, proposal_kind,
            merge_key, suggested_scope, payload_json, proposal_seq, status,
            created_at_ms, updated_at_ms
         ) VALUES (
            'cp-bad-1', 'thr-v23', 'ws-v23', 'req-bad-1', 'credential_guide',
            'gh-token', 'thread', '{}', 1, 'pending', ?1, ?1
         )",
        params![now],
    );
    assert!(
        bad_cred_scope.is_err(),
        "context_proposals CHECK must reject credential_guide with suggested_scope='thread'"
    );

    // 4. Partial unique index `ux_pinned_facts_active_thread_topic` allows superseded history
    //    while rejecting two simultaneous `active` facts on the same `(thread_id, topic_key)`.
    db.conn()
        .execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, status, topic_key, content_seq, created_at_ms, updated_at_ms
             ) VALUES ('f-old', 'thread', 'thr-v23', NULL, 1, 'task_constraint', '8080', 4, 'superseded', 'dev.api.port', 1, ?1, ?1)",
            params![now],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, status, topic_key, content_seq, created_at_ms, updated_at_ms
             ) VALUES ('f-cur', 'thread', 'thr-v23', NULL, 2, 'task_constraint', '8081', 4, 'active', 'dev.api.port', 2, ?1, ?1)",
            params![now],
        )
        .unwrap();
    let dup_active = db.conn().execute(
        "INSERT INTO pinned_facts (
            fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
            content, byte_len, status, topic_key, content_seq, created_at_ms, updated_at_ms
         ) VALUES ('f-dup', 'thread', 'thr-v23', NULL, 3, 'task_constraint', '8082', 4, 'active', 'dev.api.port', 3, ?1, ?1)",
        params![now],
    );
    assert!(
        dup_active.is_err(),
        "ux_pinned_facts_active_thread_topic must reject duplicate active topic_key in same thread"
    );

    // 5. `apply_migration_024_in_tx` is idempotent on an already-v24 DB.
    {
        let tx = db.conn_mut().transaction().unwrap();
        apply_migration_024_in_tx(&tx).expect("migration 024 must be idempotent");
        tx.commit().unwrap();
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo164_fixed_approval_rule_bound_to_long_session_and_agy_1x_safe() {
    assert!(
        CONTEXT_APPROVAL_FIXED_RULE_TEXT.len() <= MAX_CONTEXT_APPROVAL_RULE_BYTES,
        "fixed approval rule must stay <= {MAX_CONTEXT_APPROVAL_RULE_BYTES} B, got {} B",
        CONTEXT_APPROVAL_FIXED_RULE_TEXT.len()
    );

    let root = temp_wo164_dir("fixed-rule-agy");
    let ws_dir = root.join("ws");
    let agy_dir = root.join("agy-state");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = root.join("workbench.db");
    let (agy_cfg, agy_wire_log) = create_fake_agy_launch_config(&agy_dir, &ws_dir, false);

    let handle = CoreRuntime::spawn_file(
        db_path.clone(),
        CoreRuntimeConfig::default().with_agy_launch(agy_cfg),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "WO-164 Agy Rule Test".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let tid = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&handle, &mut guard).event {
            break thread.id;
        }
    };

    // Enable Long-Session Optimization -> automatically enables fixed approval rule with 0 user facts.
    handle
        .try_send(UiCommand::SetThreadLongSessionEnabled {
            thread_id: tid.clone(),
            enabled: true,
        })
        .unwrap();
    let dl_en = Instant::now() + Duration::from_secs(5);
    let mut saw_rule_enabled = false;
    while Instant::now() < dl_en {
        if let CoreEvent::ThreadContextInspectorLoaded(snap) = wait_event(&handle, &mut guard).event
            && snap.thread_id == tid
        {
            assert!(snap.approval_rule_enabled, "enabling long session must enable fixed rule");
            assert!(
                snap.active_facts.is_empty(),
                "fixed approval rule must NEVER be written as a pinned_facts row"
            );
            saw_rule_enabled = true;
            break;
        }
    }
    assert!(saw_rule_enabled, "expected ThreadContextInspectorLoaded after enabling long session");

    let send_and_wait = |text: &str, guard: &mut EventSeqGuard| {
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id.clone(),
                thread_id: Some(tid.clone()),
                content: text.into(),
                harness: HarnessKind::Agy,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(12);
        while Instant::now() < dl {
            if let CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut *guard).event
                && thread_id == tid
            {
                return;
            }
        }
        panic!("timed out waiting for Agy turn completion on prompt: {text}");
    };

    // Turn 1: delivers fixed rule once.
    send_and_wait("第一轮：确认架构边界", &mut guard);
    // Turn 2: already confirmed -> NO redundant fixed rule.
    send_and_wait("第二轮：继续执行", &mut guard);
    // Turn 3: `/compact` -> raw `/compact`, never wrapped.
    send_and_wait("/compact", &mut guard);

    // Disable Long-Session Optimization -> sets one-shot stop notice without deleting facts.
    handle
        .try_send(UiCommand::SetThreadLongSessionEnabled {
            thread_id: tid.clone(),
            enabled: false,
        })
        .unwrap();
    let dl_dis = Instant::now() + Duration::from_secs(5);
    let mut saw_rule_disabled = false;
    while Instant::now() < dl_dis {
        if let CoreEvent::ThreadContextInspectorLoaded(snap) = wait_event(&handle, &mut guard).event
            && snap.thread_id == tid
            && !snap.approval_rule_enabled
        {
            saw_rule_disabled = true;
            break;
        }
    }
    assert!(saw_rule_disabled, "expected inspector update with approval_rule_enabled=false");

    // Turn 4: delivers one-shot stop notice.
    send_and_wait("第四轮：关闭优化后首轮", &mut guard);
    // Turn 5: stop notice cleared -> completely clean user prompt.
    send_and_wait("第五轮：彻底静默", &mut guard);

    handle.shutdown_sync();

    // Verify Agy 1x quota protection across EVERY wire frame (`session/new`, `session/load`, `session/fork`).
    let raw_log = std::fs::read_to_string(&agy_wire_log).expect("read agy wire log");
    assert!(
        !raw_log.contains("systemPrompt"),
        "Agy wire frames must NEVER carry custom systemPrompt (protects 1x quota)"
    );
    let mut prompts: Vec<String> = Vec::new();
    for line in raw_log.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("event").and_then(Value::as_str) != Some("recv") {
            continue;
        }
        let Some(msg) = v.get("msg") else { continue };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
        if matches!(method, "session/new" | "session/load" | "session/fork")
            && let Some(params_obj) = msg.get("params").and_then(Value::as_object)
        {
            AgyClient::assert_agy_open_params_free_of_custom_system_prompt(method, params_obj)
                .expect("Agy open params must stay free of custom systemPrompt");
        }
        if method == "session/prompt"
            && let Some(text) = msg.pointer("/params/prompt/0/text").and_then(Value::as_str)
        {
            prompts.push(text.to_string());
        }
    }

    assert_eq!(prompts.len(), 5, "expected 5 Agy wire prompts, got: {prompts:?}");
    assert!(
        prompts[0].contains(CONTEXT_APPROVAL_FIXED_RULE_TEXT),
        "Turn 1 must inject fixed approval rule, got: {}",
        prompts[0]
    );
    assert_eq!(
        strip_managed_context_envelope(&prompts[0], None).clean_text,
        "第一轮：确认架构边界"
    );
    assert_eq!(
        prompts[1], "第二轮：继续执行",
        "Turn 2 must NOT redundantly re-send fixed approval rule"
    );
    assert_eq!(prompts[2], "/compact", "/compact must remain 100% clean");
    assert!(
        prompts[3].contains(CONTEXT_APPROVAL_STOP_NOTICE_TEXT),
        "Turn 4 after disabling must send one-shot stop notice, got: {}",
        prompts[3]
    );
    assert!(
        !prompts[3].contains(CONTEXT_APPROVAL_FIXED_RULE_TEXT),
        "Turn 4 must NOT contain active fixed approval rule"
    );
    assert_eq!(
        prompts[4], "第五轮：彻底静默",
        "Turn 5 must be clean after one-shot stop notice is confirmed"
    );

    // Budget preflight gate: when active facts leave no room for the fixed rule within 4096 B,
    // `preflight_enable_long_session_budget` refuses with BudgetExceeded (422).
    let mut db = WorkbenchDb::open(&db_path).unwrap();
    let now = unix_epoch_ms();
    let mut added = 0usize;
    for i in 0..10 {
        let body = format!("大块约束{i}: {}", "X".repeat(380));
        if db
            .add_pinned_fact(
                FactScopeKind::Thread,
                Some(&tid),
                None,
                FactKind::TaskConstraint,
                &body,
                None,
                None,
                now + i as i64,
            )
            .is_ok()
        {
            added += 1;
        } else {
            break;
        }
    }
    assert!(added >= 8, "expected to fill near 4096 B budget, added={added}");
    match db.preflight_enable_long_session_budget(&tid) {
        Err(ContextMutationError::BudgetExceeded(_)) => {}
        other => panic!(
            "preflight_enable_long_session_budget must fail with BudgetExceeded when near 4096 B, got {other:?}"
        ),
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo164_proposal_timeline_dedupe_and_supersede_semantics() {
    let root = temp_wo164_dir("timeline-dedupe");
    let db_path = root.join("workbench.db");
    let now = 1_710_000_000_000i64;
    let mut db = WorkbenchDb::open(&db_path).unwrap();

    let proj = db.open_or_create_project("/tmp/wo164-timeline", now).unwrap();
    let thr = db
        .create_thread(&proj.id, "Timeline", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    db.set_thread_long_session_enabled(&thr.id, true, now + 1)
        .unwrap();

    // T1: Propose `dev.api.port = 8080` (with uppercase input to verify normalization -> `dev.api.port`).
    let p1 = match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-1".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "Dev.API.Port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8080".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 10,
        )
        .unwrap()
    {
        ProposeContextOutcome::Pending {
            proposal,
            superseded_count,
            ..
        } => {
            assert_eq!(superseded_count, 0);
            assert_eq!(proposal.payload.merge_key(), "dev.api.port");
            proposal
        }
        other => panic!("expected Pending p1, got {other:?}"),
    };

    // Idempotent retry with same `(thread_id, request_id)` + identical payload -> Duplicate.
    match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-1".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8080".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 11,
        )
        .unwrap()
    {
        ProposeContextOutcome::Duplicate { proposal_id, .. } => {
            assert_eq!(proposal_id, p1.proposal_id);
        }
        other => panic!("expected Duplicate, got {other:?}"),
    }

    // Same `(thread_id, request_id)` + DIFFERENT payload -> 409 RequestIdConflict.
    match db.propose_context(
        ProposeContextParams {
            thread_id: thr.id.clone(),
            project_id: proj.id.clone(),
            request_id: "req-1".into(),
            payload: ContextProposalPayload::Fact {
                topic_key: "dev.api.port".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "后端端口 9999".into(),
                suggested_scope: FactScopeKind::Thread,
            },
            source_item_id: None,
            source_item_seq: None,
        },
        now + 12,
    ) {
        Err(ContextMutationError::RequestIdConflict(_)) => {}
        other => panic!("expected RequestIdConflict, got {other:?}"),
    }

    // Approve T1 -> active v1 fact.
    let res1 = db
        .resolve_context_proposal(
            ResolveContextProposalParams {
                thread_id: thr.id.clone(),
                proposal_id: p1.proposal_id.clone(),
                expected_proposal_seq: p1.proposal_seq,
                expected_target: ExpectedContextTarget::Missing,
                decision: ContextProposalDecision::KeepFact {
                    scope: FactScopeKind::Thread,
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8080".into(),
                },
            },
            now + 20,
        )
        .unwrap();
    let f1 = res1.resolved_fact.expect("f1 created");
    assert_eq!(f1.revision, 1);
    assert_eq!(f1.topic_key.as_deref(), Some("dev.api.port"));

    // T2: Model proposes 8081 -> pending p2.
    let p2 = match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-2".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8081".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 30,
        )
        .unwrap()
    {
        ProposeContextOutcome::Pending { proposal, .. } => proposal,
        other => panic!("expected Pending p2, got {other:?}"),
    };

    // T3: Model proposes 8082 on the same `topic_key` -> supersedes p2 automatically!
    let p3 = match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-3".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8082".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 40,
        )
        .unwrap()
    {
        ProposeContextOutcome::Pending {
            proposal,
            superseded_count,
            ..
        } => {
            assert_eq!(superseded_count, 1, "p3 must supersede p2");
            proposal
        }
        other => panic!("expected Pending p3, got {other:?}"),
    };
    let pending_now = db.list_pending_context_proposals_for_thread(&thr.id).unwrap();
    assert_eq!(pending_now.len(), 1);
    assert_eq!(pending_now[0].proposal_id, p3.proposal_id);

    // T4: Human edits p3 inline to `后端端口 8083` and approves -> f1 superseded, f2 v2 active!
    let res4 = db
        .resolve_context_proposal(
            ResolveContextProposalParams {
                thread_id: thr.id.clone(),
                proposal_id: p3.proposal_id.clone(),
                expected_proposal_seq: p3.proposal_seq,
                expected_target: ExpectedContextTarget::Existing {
                    record_id: f1.fact_id.clone(),
                    revision: f1.revision,
                },
                decision: ContextProposalDecision::KeepFact {
                    scope: FactScopeKind::Thread,
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8083".into(),
                },
            },
            now + 50,
        )
        .unwrap();
    let f2 = res4.resolved_fact.expect("f2 created");
    assert_eq!(f2.revision, 2);
    assert_eq!(f2.content, "后端端口 8083");
    let f1_after = db.get_pinned_fact(&f1.fact_id).unwrap().unwrap();
    assert_eq!(f1_after.status, FactStatus::Superseded);
    assert_eq!(
        f1_after.superseded_by_fact_id.as_deref(),
        Some(f2.fact_id.as_str())
    );

    // Effective context set renders ONLY latest authoritative `8083` (never 8080/8081/8082).
    let eff = db
        .compute_effective_context_set_for_thread(&thr.id, Vec::new())
        .unwrap();
    let rendered = match render_dynamic_context_block(&eff, MAX_PINNED_FACTS_BYTES) {
        FactBlockRenderOutcome::Rendered { text, .. } => text,
        other => panic!("expected Rendered, got {other:?}"),
    };
    assert!(rendered.contains("后端端口 8083"));
    assert!(!rendered.contains("8080"));
    assert!(!rendered.contains("8081"));
    assert!(!rendered.contains("8082"));

    // T5: Delayed approval on superseded p2 fails with 409 StaleProposal; 8083 v2 untouched!
    match db.resolve_context_proposal(
        ResolveContextProposalParams {
            thread_id: thr.id.clone(),
            proposal_id: p2.proposal_id.clone(),
            expected_proposal_seq: p2.proposal_seq,
            expected_target: ExpectedContextTarget::Existing {
                record_id: f1.fact_id.clone(),
                revision: 1,
            },
            decision: ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Thread,
                topic_key: "dev.api.port".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "后端端口 8081".into(),
            },
        },
        now + 60,
    ) {
        Err(ContextMutationError::StaleProposal(_)) => {}
        other => panic!("expected StaleProposal for p2, got {other:?}"),
    }
    let active_facts = db.list_pinned_facts_for_thread(&thr.id, true).unwrap();
    assert_eq!(active_facts.len(), 1);
    assert_eq!(active_facts[0].content, "后端端口 8083");
    assert_eq!(active_facts[0].revision, 2);

    // AlreadyActive check: create obsolete pending 8084, then re-propose already-active 8083 ->
    // returns AlreadyActive and supersedes obsolete 8084!
    let _p4 = db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-4".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8084".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 70,
        )
        .unwrap();
    match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-5".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "dev.api.port".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "后端端口 8083".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 80,
        )
        .unwrap()
    {
        ProposeContextOutcome::AlreadyActive {
            superseded_count, ..
        } => {
            assert_eq!(superseded_count, 1, "AlreadyActive must clear obsolete pending card");
        }
        other => panic!("expected AlreadyActive, got {other:?}"),
    }
    assert!(
        db.list_pending_context_proposals_for_thread(&thr.id)
            .unwrap()
            .is_empty()
    );

    // Ignore suppression: ignore a proposal -> identical re-proposal suppressed, new value allowed!
    let p_ign = match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-ign-1".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "lint.rule".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "禁止 unwrap".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 90,
        )
        .unwrap()
    {
        ProposeContextOutcome::Pending { proposal, .. } => proposal,
        other => panic!("expected Pending, got {other:?}"),
    };
    db.resolve_context_proposal(
        ResolveContextProposalParams {
            thread_id: thr.id.clone(),
            proposal_id: p_ign.proposal_id.clone(),
            expected_proposal_seq: p_ign.proposal_seq,
            expected_target: ExpectedContextTarget::Missing,
            decision: ContextProposalDecision::Ignore,
        },
        now + 95,
    )
    .unwrap();
    assert!(matches!(
        db.propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-ign-2".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "lint.rule".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "禁止 unwrap".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 100,
        )
        .unwrap(),
        ProposeContextOutcome::Suppressed { .. }
    ));
    assert!(matches!(
        db.propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-ign-3".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "lint.rule".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "生产代码禁止 unwrap，测试允许".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 105,
        )
        .unwrap(),
        ProposeContextOutcome::Pending { .. }
    ));

    // Credential guide proposal forces `require_approval = true` even when caller sends `false`.
    let p_cred = match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-cred-1".into(),
                payload: ContextProposalPayload::CredentialGuide {
                    alias: "gh-release".into(),
                    purpose: "发布 GitHub Release".into(),
                    allowed_actions: vec!["read".into(), "release".into()],
                    usage_hint: "读取 $GH_RELEASE_TOKEN".into(),
                    require_approval: false,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 110,
        )
        .unwrap()
    {
        ProposeContextOutcome::Pending { proposal, .. } => proposal,
        other => panic!("expected Pending credential proposal, got {other:?}"),
    };
    match &p_cred.payload {
        ContextProposalPayload::CredentialGuide {
            require_approval, ..
        } => assert!(
            *require_approval,
            "model credential proposal MUST force require_approval = true"
        ),
        _ => panic!("expected CredentialGuide payload"),
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo164_cross_scope_topic_key_latest_wins_and_revocation_tombstone() {
    let make = |id: &str,
                scope: FactScopeKind,
                topic: Option<&str>,
                content: &str,
                seq: i64,
                status: FactStatus| PinnedFact {
        fact_id: id.into(),
        scope_kind: scope,
        thread_id: (scope == FactScopeKind::Thread).then(|| "thr-a".into()),
        project_id: (scope == FactScopeKind::Project).then(|| "ws-1".into()),
        revision: 1,
        fact_kind: FactKind::TaskConstraint,
        content: content.into(),
        byte_len: content.len(),
        source_item_id: None,
        source_item_seq: None,
        status,
        superseded_by_fact_id: None,
        topic_key: topic.map(str::to_string),
        content_seq: seq,
        created_at_ms: seq,
        updated_at_ms: seq,
    };

    // Legacy fact with topic_key = None always co-exists.
    let legacy = make(
        "f-legacy",
        FactScopeKind::Thread,
        None,
        "旧版无主题规则",
        50,
        FactStatus::Active,
    );

    // T1: Project seq 100 = 8080, Thread A seq 110 = 8081 -> Thread A sees 8081.
    let proj_100 = make(
        "f-p-100",
        FactScopeKind::Project,
        Some("deploy.port"),
        "8080",
        100,
        FactStatus::Active,
    );
    let thr_a_110 = make(
        "f-ta-110",
        FactScopeKind::Thread,
        Some("deploy.port"),
        "8081",
        110,
        FactStatus::Active,
    );
    let merged_1 = resolve_effective_facts(
        std::slice::from_ref(&proj_100),
        &[legacy.clone(), thr_a_110.clone()],
    );
    let topic_facts_1: Vec<_> = merged_1
        .iter()
        .filter(|f| f.topic_key.as_deref() == Some("deploy.port"))
        .collect();
    assert_eq!(topic_facts_1.len(), 1);
    assert_eq!(topic_facts_1[0].content, "8081");
    assert!(merged_1.iter().any(|f| f.fact_id == "f-legacy"));

    // T2: Project updated to seq 120 = 9000 -> beats stale Thread A seq 110 = 8081!
    let proj_120 = make(
        "f-p-120",
        FactScopeKind::Project,
        Some("deploy.port"),
        "9000",
        120,
        FactStatus::Active,
    );
    let merged_2 = resolve_effective_facts(
        std::slice::from_ref(&proj_120),
        &[legacy.clone(), thr_a_110.clone()],
    );
    let topic_facts_2: Vec<_> = merged_2
        .iter()
        .filter(|f| f.topic_key.as_deref() == Some("deploy.port"))
        .collect();
    assert_eq!(topic_facts_2.len(), 1);
    assert_eq!(topic_facts_2[0].content, "9000");

    // T3: Thread B newer override seq 130 = 9001 is REVOKED -> tombstone MUST NOT resurrect older Project 9000 (seq 120)!
    let thr_b_revoked_130 = make(
        "f-tb-130",
        FactScopeKind::Thread,
        Some("deploy.port"),
        "9001",
        130,
        FactStatus::Revoked,
    );
    let merged_3 = resolve_effective_facts(
        std::slice::from_ref(&proj_120),
        &[thr_b_revoked_130],
    );
    assert!(
        merged_3
            .iter()
            .all(|f| f.topic_key.as_deref() != Some("deploy.port")),
        "revoking newer thread fact must act as tombstone and NOT resurrect older project fact"
    );

    // T4: Revoking shadowed OLDER Thread A override (seq 110) must NOT clobber newer Project 9000 (seq 120)!
    let thr_a_revoked_110 = make(
        "f-ta-110",
        FactScopeKind::Thread,
        Some("deploy.port"),
        "8081",
        110,
        FactStatus::Revoked,
    );
    let merged_4 = resolve_effective_facts(
        std::slice::from_ref(&proj_120),
        &[thr_a_revoked_110],
    );
    assert_eq!(merged_4.len(), 1);
    assert_eq!(merged_4[0].content, "9000");
}

#[test]
fn wo164_human_direct_correction_fact_and_credential_guide_in_place() {
    let root = temp_wo164_dir("human-edit");
    let ws_dir = root.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = root.join("workbench.db");
    let now = 1_710_000_100_000i64;

    let (proj_id, pi_tid, fact_id, guide_id, sc_path) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        let pi_thr = db
            .create_thread(&proj.id, "Pi Edit", HarnessKind::Pi, None, None, None, now)
            .unwrap();
        db.set_thread_long_session_enabled(&pi_thr.id, true, now + 1)
            .unwrap();

        // Create topic-keyed active fact via proposal approval.
        let p = match db
            .propose_context(
                ProposeContextParams {
                    thread_id: pi_thr.id.clone(),
                    project_id: proj.id.clone(),
                    request_id: "req-seed-1".into(),
                    payload: ContextProposalPayload::Fact {
                        topic_key: "db.port".into(),
                        fact_kind: FactKind::TaskConstraint,
                        content: "PostgreSQL 端口 5432".into(),
                        suggested_scope: FactScopeKind::Thread,
                    },
                    source_item_id: None,
                    source_item_seq: None,
                },
                now + 2,
            )
            .unwrap()
        {
            ProposeContextOutcome::Pending { proposal, .. } => proposal,
            other => panic!("expected Pending, got {other:?}"),
        };
        let f = db
            .resolve_context_proposal(
                ResolveContextProposalParams {
                    thread_id: pi_thr.id.clone(),
                    proposal_id: p.proposal_id,
                    expected_proposal_seq: p.proposal_seq,
                    expected_target: ExpectedContextTarget::Missing,
                    decision: ContextProposalDecision::KeepFact {
                        scope: FactScopeKind::Thread,
                        topic_key: "db.port".into(),
                        fact_kind: FactKind::TaskConstraint,
                        content: "PostgreSQL 端口 5432".into(),
                    },
                },
                now + 3,
            )
            .unwrap()
            .resolved_fact
            .unwrap();

        // Add a stale pending proposal on the same `db.port` so we verify in-place edit supersedes it.
        let _stale_p = db
            .propose_context(
                ProposeContextParams {
                    thread_id: pi_thr.id.clone(),
                    project_id: proj.id.clone(),
                    request_id: "req-stale-2".into(),
                    payload: ContextProposalPayload::Fact {
                        topic_key: "db.port".into(),
                        fact_kind: FactKind::TaskConstraint,
                        content: "PostgreSQL 端口 5433".into(),
                        suggested_scope: FactScopeKind::Thread,
                    },
                    source_item_id: None,
                    source_item_seq: None,
                },
                now + 4,
            )
            .unwrap();

        let guide = db
            .upsert_project_credential_guide(
                &proj.id,
                "gh-prod",
                "生产发布",
                &["read".into()],
                "从 $GH_PROD_TOKEN 读取",
                true,
                now + 5,
            )
            .unwrap();

        let sc_path = publish_pi_sidecar_after_tx(
            &root,
            &PiContextSidecarPayload {
                schema_version: PI_SIDECAR_SCHEMA_VERSION,
                invalidated: false,
                thread_id: pi_thr.id.clone(),
                project_id: proj.id.clone(),
                native_epoch: 1,
                native_session_id: None,
                branch_leaf_hint: None,
                thread_facts_revision: 1,
                project_facts_revision: 0,
                project_profile_revision: 1,
                effective_digest: "pre-edit-digest".into(),
                revoked_all: false,
                recovery_block: "PostgreSQL 端口 5432".into(),
                updated_at_ms: now + 6,
            },
        )
        .unwrap();

        // Store-level secret & stale revision guards.
        let leaky = format!("{}1234567890abcdef1234567890abcdef1234", "ghp_");
        assert!(matches!(
            db.update_pinned_fact_checked(
                &f.fact_id,
                1,
                Some("db.port"),
                FactKind::TaskConstraint,
                &format!("token={leaky}"),
                now + 7,
            ),
            Err(ContextMutationError::SecretDetected(_))
        ));
        assert!(matches!(
            db.update_pinned_fact_checked(
                &f.fact_id,
                99,
                Some("db.port"),
                FactKind::TaskConstraint,
                "stale edit",
                now + 8,
            ),
            Err(ContextMutationError::RevisionConflict(_))
        ));

        (proj.id, pi_thr.id, f.fact_id, guide.guide_id, sc_path)
    };

    // Live CoreRuntime `UiCommand::UpdatePinnedFact` + `UiCommand::UpdateProjectCredentialGuide`.
    let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::UpdatePinnedFact {
            operation_id: "op-fact-edit-1".into(),
            fact_id: fact_id.clone(),
            expected_revision: 1,
            topic_key: Some("db.port".into()),
            fact_kind: FactKind::AcceptanceCriteria,
            content: "PostgreSQL 端口已改为 5439".into(),
        })
        .unwrap();
    let dl1 = Instant::now() + Duration::from_secs(5);
    let mut saw_fact_ok = false;
    while Instant::now() < dl1 {
        if let CoreEvent::ContextMutationResult {
            operation_id,
            ok,
            ..
        } = wait_event(&handle, &mut guard).event
            && operation_id == "op-fact-edit-1"
        {
            assert!(ok, "UpdatePinnedFact must succeed");
            saw_fact_ok = true;
            break;
        }
    }
    assert!(saw_fact_ok, "expected ContextMutationResult for op-fact-edit-1");

    // Step-0/Step-2 Pi sidecar updated cleanly with latest edited fact (not stale 5432).
    let sc_after_fact = read_pi_sidecar(&sc_path).unwrap();
    assert!(
        sc_after_fact.invalidated || sc_after_fact.recovery_block.contains("5439"),
        "Pi sidecar must reflect or invalidate stale 5432 content after UpdatePinnedFact"
    );

    // Rename credential guide alias IN PLACE by `(guide_id, expected_revision = 1)` -> NO duplicate row!
    handle
        .try_send(UiCommand::UpdateProjectCredentialGuide {
            operation_id: "op-guide-edit-1".into(),
            guide_id: guide_id.clone(),
            expected_revision: 1,
            alias: "gh-release-v2".into(),
            purpose: "正式版发布鉴权".into(),
            allowed_actions: vec!["read".into(), "publish".into()],
            usage_hint: "从 $GH_RELEASE_V2 读取".into(),
            require_approval: true,
        })
        .unwrap();
    let dl2 = Instant::now() + Duration::from_secs(5);
    let mut saw_guide_ok = false;
    while Instant::now() < dl2 {
        if let CoreEvent::ContextMutationResult {
            operation_id,
            ok,
            ..
        } = wait_event(&handle, &mut guard).event
            && operation_id == "op-guide-edit-1"
        {
            assert!(ok, "UpdateProjectCredentialGuide must succeed");
            saw_guide_ok = true;
            break;
        }
    }
    assert!(saw_guide_ok, "expected ContextMutationResult for op-guide-edit-1");

    // Stale revision (expected_revision = 1 again after bump to v2) -> ok = false, revision_conflict.
    handle
        .try_send(UiCommand::UpdateProjectCredentialGuide {
            operation_id: "op-guide-stale".into(),
            guide_id: guide_id.clone(),
            expected_revision: 1,
            alias: "gh-stale".into(),
            purpose: "stale".into(),
            allowed_actions: vec![],
            usage_hint: "".into(),
            require_approval: true,
        })
        .unwrap();
    let dl3 = Instant::now() + Duration::from_secs(5);
    let mut saw_stale = false;
    while Instant::now() < dl3 {
        if let CoreEvent::ContextMutationResult {
            operation_id,
            ok,
            error_code,
            ..
        } = wait_event(&handle, &mut guard).event
            && operation_id == "op-guide-stale"
        {
            assert!(!ok);
            assert_eq!(error_code.as_deref(), Some("revision_conflict"));
            saw_stale = true;
            break;
        }
    }
    assert!(saw_stale, "expected stale revision_conflict result");

    handle.shutdown_sync();

    let db = WorkbenchDb::open(&db_path).unwrap();
    let updated_fact = db.get_pinned_fact(&fact_id).unwrap().unwrap();
    assert_eq!(updated_fact.revision, 2);
    assert_eq!(updated_fact.fact_kind, FactKind::AcceptanceCriteria);
    assert_eq!(updated_fact.content, "PostgreSQL 端口已改为 5439");
    assert!(
        db.list_pending_context_proposals_for_thread(&pi_tid)
            .unwrap()
            .is_empty(),
        "in-place fact edit must supersede stale pending card on same topic_key"
    );

    let guides = db.list_project_credential_guides(&proj_id, false).unwrap();
    assert_eq!(guides.len(), 1, "in-place alias rename must NOT create duplicate credential guides");
    assert_eq!(guides[0].guide_id, guide_id);
    assert_eq!(guides[0].alias, "gh-release-v2");
    assert_eq!(guides[0].revision, 2);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo164_codex_dynamic_tool_and_session_pipe_security_boundaries() {
    // 1. Dynamic tool registration: present in Standard, strictly absent in ReadOnlyReview.
    let std_tools = default_workbench_dynamic_tools();
    assert!(
        std_tools.iter().any(|t| t.name == "context_propose"),
        "default_workbench_dynamic_tools must expose context_propose"
    );
    let ro_tools = readonly_review_dynamic_tools();
    assert!(
        ro_tools.iter().all(|t| t.name != "context_propose"),
        "readonly_review_dynamic_tools MUST NEVER expose context_propose"
    );

    let root = temp_wo164_dir("pipe-security");
    let ws_dir = root.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = root.join("workbench.db");
    let now = 1_710_000_200_000i64;

    let (tid, legacy_codex_tid) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        let t = db
            .create_thread(&proj.id, "PipeSec", HarnessKind::Pi, None, None, None, now)
            .unwrap();
        let legacy_codex = db
            .create_thread(
                &proj.id,
                "LegacyCodex",
                HarnessKind::Codex,
                None,
                None,
                Some("codex-old-sid-77"),
                now,
            )
            .unwrap();
        (t.id, legacy_codex.id)
    };

    let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    // 2. ReadOnlyReview credential MUST be blocked with 403 at pipe gate before reaching CoreWorker.
    let ro_cred = handle
        .session_credentials()
        .issue_with_capability_profile(
            &tid,
            HarnessKind::Codex,
            CapabilityProfile::ReadOnlyReview,
            None,
        )
        .unwrap();
    let ro_req = serde_json::to_string(&PipeControlRequest {
        token: ro_cred.token.clone(),
        command: SessionControlCommand::ContextPropose,
        request_id: Some("req-ro-1".into()),
        args: json!({
            "kind": "fact",
            "topic_key": "ro.attempt",
            "fact_kind": "task_constraint",
            "content": "readonly should fail",
            "suggested_scope": "thread",
            "request_id": "req-ro-1",
        }),
        client_schema_version: Some(CURRENT_SCHEMA_VERSION),
    })
    .unwrap();
    let ro_resp = handle_pipe_request_line(&ro_req, handle.session_credentials(), handle.control());
    assert!(!ro_resp.ok);
    assert_eq!(ro_resp.status_code, 403);

    // 3. Standard credential while long-session optimization is OFF -> 403 context_optimization_disabled.
    let std_cred = handle
        .session_credentials()
        .issue(&tid, HarnessKind::Pi, None)
        .unwrap();
    let send_pipe = |req_id: &str, args: Value| {
        let line = serde_json::to_string(&PipeControlRequest {
            token: std_cred.token.clone(),
            command: SessionControlCommand::ContextPropose,
            request_id: Some(req_id.to_string()),
            args,
            client_schema_version: Some(CURRENT_SCHEMA_VERSION),
        })
        .unwrap();
        handle_pipe_request_line(&line, handle.session_credentials(), handle.control())
    };

    let off_resp = send_pipe(
        "req-off-1",
        json!({
            "kind": "fact",
            "topic_key": "build.mode",
            "fact_kind": "task_constraint",
            "content": "release only",
            "suggested_scope": "thread",
            "request_id": "req-off-1",
        }),
    );
    assert!(!off_resp.ok);
    assert_eq!(off_resp.status_code, 403);
    assert_eq!(
        off_resp.error.as_deref(),
        Some("context_optimization_disabled")
    );

    // Enable long-session optimization on `tid`.
    handle
        .try_send(UiCommand::SetThreadLongSessionEnabled {
            thread_id: tid.clone(),
            enabled: true,
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl {
        if let CoreEvent::ThreadContextInspectorLoaded(s) = wait_event(&handle, &mut guard).event
            && s.thread_id == tid
            && s.approval_rule_enabled
        {
            break;
        }
    }

    // 4. Plaintext secret & live P4D_SESSION_TOKEN rejected with 403 WITHOUT echoing the secret!
    let fake_gh = format!("{}abcdef1234567890abcdef1234567890abcd", "ghp_");
    let secret_resp = send_pipe(
        "req-sec-1",
        json!({
            "kind": "fact",
            "topic_key": "secret.leak",
            "fact_kind": "task_constraint",
            "content": format!("使用令牌 {fake_gh}"),
            "suggested_scope": "thread",
            "request_id": "req-sec-1",
        }),
    );
    assert!(!secret_resp.ok);
    assert_eq!(secret_resp.status_code, 403);
    let sec_serialized = serde_json::to_string(&secret_resp).unwrap();
    assert!(
        !sec_serialized.contains(&fake_gh),
        "error response MUST NEVER echo plaintext secret"
    );

    let live_tok_resp = send_pipe(
        "req-sec-live",
        json!({
            "kind": "fact",
            "topic_key": "host.token",
            "fact_kind": "task_constraint",
            "content": format!("remember {}", std_cred.token),
            "suggested_scope": "thread",
            "request_id": "req-sec-live",
        }),
    );
    assert!(!live_tok_resp.ok);
    assert_eq!(live_tok_resp.status_code, 403);
    let live_serialized = serde_json::to_string(&live_tok_resp).unwrap();
    assert!(
        !live_serialized.contains(&std_cred.token),
        "error response MUST NEVER echo live P4D_SESSION_TOKEN"
    );

    // 5. Credential guide with suggested_scope = 'thread' -> 400 invalid_proposal.
    let bad_scope_resp = send_pipe(
        "req-bad-scope",
        json!({
            "kind": "credential_guide",
            "alias": "aws-dev",
            "purpose": "部署",
            "suggested_scope": "thread",
            "request_id": "req-bad-scope",
        }),
    );
    assert!(!bad_scope_resp.ok);
    assert_eq!(bad_scope_resp.status_code, 400);

    // 6. Rate limiting: > MAX_PROPOSALS_PER_WINDOW (12) within 60s -> 429 proposal_limit_reached.
    for i in 0..MAX_PROPOSALS_PER_WINDOW {
        let r = send_pipe(
            &format!("req-rl-{i}"),
            json!({
                "kind": "fact",
                "topic_key": format!("rate.topic.{i}"),
                "fact_kind": "task_constraint",
                "content": format!("规则条目 {i}"),
                "suggested_scope": "thread",
                "request_id": format!("req-rl-{i}"),
            }),
        );
        assert!(r.ok, "proposal #{i} within rate window must succeed: {r:?}");
    }
    let over_rl = send_pipe(
        "req-rl-over",
        json!({
            "kind": "fact",
            "topic_key": "rate.topic.over",
            "fact_kind": "task_constraint",
            "content": "超出速率限制",
            "suggested_scope": "thread",
            "request_id": "req-rl-over",
        }),
    );
    assert!(!over_rl.ok);
    assert_eq!(over_rl.status_code, 429);

    // 7. Legacy Codex session without recorded `codex_context_tool_sid` reports `context_proposal_tool_ready = false`;
    //    recording matching SID flips it to `true`.
    handle
        .try_send(UiCommand::LoadThreadContextInspector {
            thread_id: legacy_codex_tid.clone(),
        })
        .unwrap();
    let dl_codex = Instant::now() + Duration::from_secs(5);
    let mut saw_legacy_not_ready = false;
    while Instant::now() < dl_codex {
        if let CoreEvent::ThreadContextInspectorLoaded(s) = wait_event(&handle, &mut guard).event
            && s.thread_id == legacy_codex_tid
        {
            assert!(
                !s.context_proposal_tool_ready,
                "legacy Codex session without codex_context_tool_sid must report tool not ready"
            );
            saw_legacy_not_ready = true;
            break;
        }
    }
    assert!(saw_legacy_not_ready);

    handle.shutdown_sync();

    let mut db = WorkbenchDb::open(&db_path).unwrap();
    db.record_codex_context_tool_sid(&legacy_codex_tid, "codex-old-sid-77", now + 500)
        .unwrap();
    let st = db
        .get_thread_context_state(&legacy_codex_tid)
        .unwrap()
        .unwrap();
    assert_eq!(st.codex_context_tool_sid.as_deref(), Some("codex-old-sid-77"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo164_reconcile_unknown_receipt_freshness_handoff_revision_and_skill_upgrade() {
    let root = temp_wo164_dir("gaps-and-skill");
    let db_path = root.join("workbench.db");
    let now = 1_710_000_300_000i64;
    let mut db = WorkbenchDb::open(&db_path).unwrap();

    let proj = db.open_or_create_project("/tmp/wo164-gaps", now).unwrap();
    let thr_a = db
        .create_thread(
            &proj.id,
            "Gap3 Thread",
            HarnessKind::Codex,
            None,
            None,
            Some("sid-epoch-1"),
            now,
        )
        .unwrap();
    db.set_thread_long_session_enabled(&thr_a.id, true, now + 1)
        .unwrap();
    db.ensure_thread_context_state(&thr_a.id, now + 2).unwrap();

    // Create a v2 fact on `thr_a` (via proposal v1 -> edit v2) to verify Gap #2 handoff preservation.
    let p = match db
        .propose_context(
            ProposeContextParams {
                thread_id: thr_a.id.clone(),
                project_id: proj.id.clone(),
                request_id: "req-gap2-1".into(),
                payload: ContextProposalPayload::Fact {
                    topic_key: "release.branch".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "主干发布分支 release/v1".into(),
                    suggested_scope: FactScopeKind::Thread,
                },
                source_item_id: None,
                source_item_seq: None,
            },
            now + 5,
        )
        .unwrap()
    {
        ProposeContextOutcome::Pending { proposal, .. } => proposal,
        other => panic!("expected Pending, got {other:?}"),
    };
    let f_v1 = db
        .resolve_context_proposal(
            ResolveContextProposalParams {
                thread_id: thr_a.id.clone(),
                proposal_id: p.proposal_id,
                expected_proposal_seq: p.proposal_seq,
                expected_target: ExpectedContextTarget::Missing,
                decision: ContextProposalDecision::KeepFact {
                    scope: FactScopeKind::Thread,
                    topic_key: "release.branch".into(),
                    fact_kind: FactKind::TaskConstraint,
                    content: "主干发布分支 release/v1".into(),
                },
            },
            now + 6,
        )
        .unwrap()
        .resolved_fact
        .unwrap();
    let f_v2 = db
        .update_pinned_fact_checked(
            &f_v1.fact_id,
            1,
            Some("release.branch"),
            FactKind::TaskConstraint,
            "主干发布分支 release/v2",
            now + 7,
        )
        .unwrap()
        .resolved_fact
        .unwrap();
    assert_eq!(f_v2.revision, 2);

    // Gap #2a: `FreshThread` handoff (`thr_a` Codex -> new `thr_b` Pi in same chain) inherits
    // `topic_key`, `content_seq`, and preserves `revision == 2`.
    let committed_fresh = db
        .commit_cross_harness_handoff(
            &CommitHandoffParams {
                source_thread_id: thr_a.id.clone(),
                target_harness: HarnessKind::Pi,
                target_model_id: None,
                target_thinking_level: None,
                trigger_kind: HandoffTriggerKind::ManualSwitch,
                handoff_mode: HandoffMode::FreshThread,
                resume_target_thread_id: None,
                source_user_item_id: None,
                from_cwd: None,
                from_git_branch: None,
                from_git_head_sha: None,
                carried_bytes: 16,
                omitted_turns: 0,
                drift_summary: None,
                carried_preview: None,
                append_user_message: None,
                pending_non_fact_body: Some("handoff summary fresh".into()),
                pending_target_window_tokens: Some(128_000),
                pending_replay_user_input: None,
            },
            now + 10,
        )
        .unwrap();
    let thr_b_id = committed_fresh.new_head_thread.id;
    let inherited_b = db.list_pinned_facts_for_thread(&thr_b_id, true).unwrap();
    assert_eq!(inherited_b.len(), 1);
    assert_eq!(inherited_b[0].topic_key.as_deref(), Some("release.branch"));
    assert_eq!(
        inherited_b[0].revision, 2,
        "FreshThread handoff must preserve revision > 1"
    );
    assert_eq!(inherited_b[0].content, "主干发布分支 release/v2");
    assert_eq!(inherited_b[0].content_seq, f_v2.content_seq);

    // Edit inherited fact on `thr_b` to v3, then hand off back to `thr_a` via `ResumeExisting`.
    let f_b_v3 = db
        .update_pinned_fact_checked(
            &inherited_b[0].fact_id,
            2,
            Some("release.branch"),
            FactKind::TaskConstraint,
            "主干发布分支 release/v3-pi",
            now + 12,
        )
        .unwrap()
        .resolved_fact
        .unwrap();
    assert_eq!(f_b_v3.revision, 3);

    // Gap #2b: `ResumeExisting` handoff back onto chain member `thr_a` atomically supersedes
    // `thr_a`'s stale v2 fact and syncs v3 preserving `topic_key`, `revision == 3`, `content_seq`.
    let committed_resume = db
        .commit_cross_harness_handoff(
            &CommitHandoffParams {
                source_thread_id: thr_b_id,
                target_harness: HarnessKind::Codex,
                target_model_id: None,
                target_thinking_level: None,
                trigger_kind: HandoffTriggerKind::ManualSwitch,
                handoff_mode: HandoffMode::ResumeExisting,
                resume_target_thread_id: Some(thr_a.id.clone()),
                source_user_item_id: None,
                from_cwd: None,
                from_git_branch: None,
                from_git_head_sha: None,
                carried_bytes: 16,
                omitted_turns: 0,
                drift_summary: None,
                carried_preview: None,
                append_user_message: None,
                pending_non_fact_body: Some("handoff summary resume".into()),
                pending_target_window_tokens: Some(128_000),
                pending_replay_user_input: None,
            },
            now + 14,
        )
        .unwrap();
    assert_eq!(committed_resume.new_head_thread.id, thr_a.id);
    let resumed_a = db.list_pinned_facts_for_thread(&thr_a.id, true).unwrap();
    assert_eq!(resumed_a.len(), 1);
    assert_eq!(resumed_a[0].topic_key.as_deref(), Some("release.branch"));
    assert_eq!(
        resumed_a[0].revision, 3,
        "ResumeExisting handoff must preserve revision > 1 without resetting to v1"
    );
    assert_eq!(resumed_a[0].content, "主干发布分支 release/v3-pi");
    assert_eq!(resumed_a[0].content_seq, f_b_v3.content_seq);
    assert_eq!(
        db.get_pinned_fact(&f_v2.fact_id).unwrap().unwrap().status,
        FactStatus::Superseded,
        "ResumeExisting must supersede older same-topic fact rather than revoking it"
    );
    let active_a_v3 = resumed_a[0].clone();

    // Gap #3: Stale unknown receipt reconciled AFTER newer epoch/digest is confirmed MUST mark
    // `accepted_stale` without clobbering `thread_context_states.delivered_effective_digest`!
    let eff_old = db
        .compute_effective_context_set_for_thread(&thr_a.id, Vec::new())
        .unwrap();
    let rec_old = db
        .stage_fact_delivery_receipt(
            &StageFactReceiptParams {
                receipt_id: Some("fdr-stale-old".into()),
                thread_id: thr_a.id.clone(),
                native_epoch: 1,
                native_session_id: Some("sid-epoch-1".into()),
                attempt_id: "att-old".into(),
                connection_generation: Some(1),
                compaction_generation: 0,
                thread_facts_revision: eff_old.thread_facts_revision,
                project_facts_revision: eff_old.project_facts_revision,
                project_profile_revision: eff_old.project_profile_revision,
                effective_digest: eff_old.effective_digest.clone(),
                fact_ids: vec![active_a_v3.fact_id.clone()],
                payload_sha256: sha256_hex(b"old-payload"),
                payload_bytes: 11,
                channel: "turn_prompt".into(),
                request_ref: None,
            },
            now + 20,
        )
        .unwrap();
    assert!(
        db.mark_fact_delivery_receipt_dispatched(
            &rec_old.receipt_id,
            Some("sid-epoch-1"),
            Some(1),
            None,
            now + 21,
        )
        .unwrap()
    );
    assert!(
        db.mark_fact_delivery_receipt_unknown(&rec_old.receipt_id, now + 22)
            .unwrap()
    );

    // Advance epoch + edit fact to v4 + confirm newer receipt at epoch 2.
    let new_epoch = db
        .advance_thread_native_epoch_for_relay(&thr_a.id, None, now + 30)
        .unwrap();
    assert_eq!(new_epoch, 2);
    db.update_pinned_fact_checked(
        &active_a_v3.fact_id,
        3,
        Some("release.branch"),
        FactKind::TaskConstraint,
        "主干发布分支 release/v4",
        now + 31,
    )
    .unwrap();
    let eff_new = db
        .compute_effective_context_set_for_thread(&thr_a.id, Vec::new())
        .unwrap();
    let rec_new = db
        .stage_fact_delivery_receipt(
            &StageFactReceiptParams {
                receipt_id: Some("fdr-fresh-new".into()),
                thread_id: thr_a.id.clone(),
                native_epoch: 2,
                native_session_id: Some("sid-epoch-2".into()),
                attempt_id: "att-new".into(),
                connection_generation: Some(2),
                compaction_generation: 0,
                thread_facts_revision: eff_new.thread_facts_revision,
                project_facts_revision: eff_new.project_facts_revision,
                project_profile_revision: eff_new.project_profile_revision,
                effective_digest: eff_new.effective_digest.clone(),
                fact_ids: vec![active_a_v3.fact_id.clone()],
                payload_sha256: sha256_hex(b"new-payload"),
                payload_bytes: 11,
                channel: "turn_prompt".into(),
                request_ref: None,
            },
            now + 32,
        )
        .unwrap();
    db.mark_fact_delivery_receipt_dispatched(
        &rec_new.receipt_id,
        Some("sid-epoch-2"),
        Some(2),
        None,
        now + 33,
    )
    .unwrap();
    // Bind native_session_id = 'sid-epoch-2' on thread_context_states before confirming.
    db.conn()
        .execute(
            "UPDATE thread_context_states SET native_session_id = 'sid-epoch-2' WHERE thread_id = ?1",
            params![&thr_a.id],
        )
        .unwrap();
    let conf = db
        .confirm_fact_delivery_receipt_two_phase(
            &ConfirmFactReceiptParams {
                receipt_id: rec_new.receipt_id.clone(),
                thread_id: thr_a.id.clone(),
                expected_attempt_id: "att-new".into(),
                live_connection_generation: Some(2),
                current_effective_set: eff_new.clone(),
                native_message_id: None,
                agy_bootstrap_included: false,
            },
            now + 34,
        )
        .unwrap();
    assert_eq!(conf, ReceiptConfirmOutcome::Accepted);

    // Now reconcile old unknown receipt as accepted -> MUST become AcceptedStale and preserve epoch 2 digest!
    assert!(
        db.reconcile_unknown_fact_receipt(&rec_old.receipt_id, true, now + 40)
            .unwrap()
    );
    let old_after = db
        .get_fact_delivery_receipt(&rec_old.receipt_id)
        .unwrap()
        .unwrap();
    assert_eq!(old_after.state, FactReceiptState::AcceptedStale);
    let st_after = db.get_thread_context_state(&thr_a.id).unwrap().unwrap();
    assert_eq!(
        st_after.delivered_effective_digest.as_deref(),
        Some(eff_new.effective_digest.as_str()),
        "reconciling stale unknown receipt MUST NOT clobber newer delivered_effective_digest"
    );

    // Positive Gap #3 check: a fresh unknown receipt on an unbound first-turn thread (`native_session_id = None`
    // in `thread_context_states`) with unchanged revisions MUST still reconcile to `Accepted` & `Synced`.
    let thr_fresh = db
        .create_thread(&proj.id, "FreshUnknown", HarnessKind::Codex, None, None, None, now + 45)
        .unwrap();
    let eff_fresh_thr = db
        .compute_effective_context_set_for_thread(&thr_fresh.id, Vec::new())
        .unwrap();
    let rec_fresh_unk = db
        .stage_fact_delivery_receipt(
            &StageFactReceiptParams {
                receipt_id: Some("fdr-fresh-unknown".into()),
                thread_id: thr_fresh.id.clone(),
                native_epoch: 1,
                native_session_id: Some("codex-first-turn-sid".into()),
                attempt_id: "att-fresh-unk".into(),
                connection_generation: Some(1),
                compaction_generation: 0,
                thread_facts_revision: eff_fresh_thr.thread_facts_revision,
                project_facts_revision: eff_fresh_thr.project_facts_revision,
                project_profile_revision: eff_fresh_thr.project_profile_revision,
                effective_digest: eff_fresh_thr.effective_digest.clone(),
                fact_ids: Vec::new(),
                payload_sha256: sha256_hex(b"fresh-unk"),
                payload_bytes: 9,
                channel: "turn_prompt".into(),
                request_ref: None,
            },
            now + 46,
        )
        .unwrap();
    assert!(
        db.mark_fact_delivery_receipt_dispatched(
            &rec_fresh_unk.receipt_id,
            Some("codex-first-turn-sid"),
            Some(1),
            None,
            now + 47,
        )
        .unwrap()
    );
    assert!(
        db.mark_fact_delivery_receipt_unknown(&rec_fresh_unk.receipt_id, now + 48)
            .unwrap()
    );
    assert!(
        db.reconcile_unknown_fact_receipt(&rec_fresh_unk.receipt_id, true, now + 49)
            .unwrap()
    );
    assert_eq!(
        db.get_fact_delivery_receipt(&rec_fresh_unk.receipt_id)
            .unwrap()
            .unwrap()
            .state,
        FactReceiptState::Accepted
    );
    assert_eq!(
        db.get_thread_context_state(&thr_fresh.id)
            .unwrap()
            .unwrap()
            .delivery_status,
        crate::store::ContextDeliveryStatus::Synced
    );

    // Managed SKILL.md upgrade: PREVIOUS_MANAGED_DIGESTS contains v0.1.15 digest; known previous
    // digest auto-upgrades while user-modified file returns Conflict without overwriting.
    assert!(
        PREVIOUS_MANAGED_DIGESTS.contains(
            &"19655ecdd14d8f3fa95504a7bb8a6de2a9aab71df33d5b95609113475ff58ba0"
        ),
        "PREVIOUS_MANAGED_DIGESTS must include pre-WO-164 managed skill digest"
    );
    assert!(MANAGED_DELEGATION_SKILL_MD.contains("p4d-cli context propose --json -"));

    let skill_root = root.join("skills");
    let skill_path = managed_delegation_skill_path(&skill_root);
    std::fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    let old_skill = "---\nname: p4d-delegation\n---\nlegacy pre-wo164\n";
    let old_digest = sha256_hex(old_skill.as_bytes());
    std::fs::write(&skill_path, old_skill).unwrap();
    let upgraded = ensure_managed_delegation_skill_with_previous(&skill_root, &[&old_digest])
        .expect("upgrade managed skill");
    assert_eq!(upgraded, SkillInstallStatus::Updated(skill_path.clone()));
    assert_eq!(
        sha256_hex(&std::fs::read(&skill_path).unwrap()),
        current_skill_sha256()
    );

    let custom = "# user edited skill\n";
    std::fs::write(&skill_path, custom).unwrap();
    assert!(matches!(
        ensure_managed_delegation_skill(&skill_root).unwrap(),
        SkillInstallStatus::Conflict { .. }
    ));
    assert_eq!(std::fs::read_to_string(&skill_path).unwrap(), custom);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wo164_shadowed_cross_scope_topic_resolves_target_without_revision_conflict() {
    let root = temp_wo164_dir("shadowed-scope-target");
    let ws_dir = root.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = root.join("workbench.db");

    let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };

    handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id.clone(),
            title: "Shadowed Scope P1-1".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let tid = loop {
        if let CoreEvent::ThreadCreated { thread, .. } = wait_event(&handle, &mut guard).event {
            break thread.id;
        }
    };

    handle
        .try_send(UiCommand::SetThreadLongSessionEnabled {
            thread_id: tid.clone(),
            enabled: true,
        })
        .unwrap();
    let dl_en = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl_en {
        if let CoreEvent::ThreadContextInspectorLoaded(s) = wait_event(&handle, &mut guard).event
            && s.thread_id == tid
            && s.approval_rule_enabled
        {
            break;
        }
    }

    let cred = handle
        .session_credentials()
        .issue(&tid, HarnessKind::Pi, None)
        .unwrap();
    let propose_fact = |req_id: &str, scope: &str, content: &str| -> (String, i64) {
        let req_line = serde_json::to_string(&PipeControlRequest {
            token: cred.token.clone(),
            command: SessionControlCommand::ContextPropose,
            request_id: Some(req_id.to_string()),
            args: json!({
                "kind": "fact",
                "topic_key": "deploy.port",
                "fact_kind": "task_constraint",
                "content": content,
                "suggested_scope": scope,
                "request_id": req_id,
            }),
            client_schema_version: Some(CURRENT_SCHEMA_VERSION),
        })
        .unwrap();
        let resp = handle_pipe_request_line(&req_line, handle.session_credentials(), handle.control());
        assert!(resp.ok, "proposal {req_id} must succeed: {resp:?}");
        let data = resp.data.expect("proposal data");
        (
            data["proposal_id"].as_str().unwrap().to_string(),
            data["proposal_seq"].as_i64().unwrap(),
        )
    };

    let wait_mutation_ok = |op_id: &str, guard: &mut EventSeqGuard| -> ThreadContextInspectorSnapshot {
        let dl = Instant::now() + Duration::from_secs(5);
        let mut latest_snap = None;
        let mut saw_ok = false;
        while Instant::now() < dl {
            match wait_event(&handle, &mut *guard).event {
                CoreEvent::ThreadContextInspectorLoaded(s) if s.thread_id == tid => {
                    latest_snap = Some(s);
                    if saw_ok {
                        break;
                    }
                }
                CoreEvent::ContextMutationResult {
                    operation_id,
                    ok,
                    error_code,
                    message,
                    ..
                } if operation_id == op_id => {
                    assert!(
                        ok,
                        "operation {op_id} must succeed, got error={error_code:?} msg={message:?}"
                    );
                    saw_ok = true;
                    if latest_snap.is_some() {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_ok, "expected ContextMutationResult for {op_id}");
        latest_snap.expect("expected ThreadContextInspectorLoaded")
    };

    // 1. Propose and approve Thread fact F1 (`deploy.port = 8080`, v1).
    let (p1_id, p1_seq) = propose_fact("req-shadow-1", "thread", "8080");
    handle
        .try_send(UiCommand::ResolveContextProposal {
            operation_id: "op-shadow-f1".into(),
            thread_id: tid.clone(),
            proposal_id: p1_id,
            expected_proposal_seq: p1_seq,
            expected_target: ExpectedContextTarget::Missing,
            decision: ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Thread,
                topic_key: "deploy.port".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "8080".into(),
            },
        })
        .unwrap();
    let snap_f1 = wait_mutation_ok("op-shadow-f1", &mut guard);
    let f1_id = snap_f1
        .scope_active_facts
        .iter()
        .find(|f| f.scope_kind == FactScopeKind::Thread && f.topic_key.as_deref() == Some("deploy.port"))
        .expect("F1 in scope_active_facts")
        .fact_id
        .clone();

    // 2. Propose and approve Project fact F2 (`deploy.port = 9000`, v1) -> shadows F1 in merged `active_facts`!
    let (p2_id, p2_seq) = propose_fact("req-shadow-2", "project", "9000");
    handle
        .try_send(UiCommand::ResolveContextProposal {
            operation_id: "op-shadow-f2".into(),
            thread_id: tid.clone(),
            proposal_id: p2_id,
            expected_proposal_seq: p2_seq,
            expected_target: ExpectedContextTarget::Missing,
            decision: ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Project,
                topic_key: "deploy.port".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "9000".into(),
            },
        })
        .unwrap();
    let snap_f2 = wait_mutation_ok("op-shadow-f2", &mut guard);
    assert_eq!(snap_f2.active_facts.len(), 1);
    assert_eq!(snap_f2.active_facts[0].scope_kind, FactScopeKind::Project);
    assert_eq!(snap_f2.active_facts[0].content, "9000");
    assert!(
        snap_f2
            .target_lookup_facts()
            .iter()
            .any(|f| f.fact_id == f1_id && f.scope_kind == FactScopeKind::Thread),
        "scope_active_facts must retain shadowed active thread fact F1"
    );

    // 3. New Thread proposal C (`deploy.port = 8081`): resolve expected_target from `snap.target_lookup_facts()`
    //    and approve cleanly without permanent RevisionConflict!
    let (pc_id, pc_seq) = propose_fact("req-shadow-3", "thread", "8081");
    let resolved_target = snap_f2
        .target_lookup_facts()
        .iter()
        .find(|f| f.scope_kind == FactScopeKind::Thread && f.topic_key.as_deref() == Some("deploy.port"))
        .map(|f| ExpectedContextTarget::Existing {
            record_id: f.fact_id.clone(),
            revision: f.revision,
        })
        .unwrap_or(ExpectedContextTarget::Missing);
    assert_eq!(
        resolved_target,
        ExpectedContextTarget::Existing {
            record_id: f1_id.clone(),
            revision: 1,
        }
    );

    handle
        .try_send(UiCommand::ResolveContextProposal {
            operation_id: "op-shadow-c".into(),
            thread_id: tid.clone(),
            proposal_id: pc_id,
            expected_proposal_seq: pc_seq,
            expected_target: resolved_target,
            decision: ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Thread,
                topic_key: "deploy.port".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "8081".into(),
            },
        })
        .unwrap();
    let snap_c = wait_mutation_ok("op-shadow-c", &mut guard);
    assert_eq!(snap_c.active_facts.len(), 1);
    assert_eq!(snap_c.active_facts[0].scope_kind, FactScopeKind::Thread);
    assert_eq!(snap_c.active_facts[0].content, "8081");
    assert_eq!(snap_c.active_facts[0].revision, 2);

    handle.shutdown_sync();

    let db = WorkbenchDb::open(&db_path).unwrap();
    assert_eq!(
        db.get_pinned_fact(&f1_id).unwrap().unwrap().status,
        FactStatus::Superseded,
        "F1 must be atomically superseded by approved Thread proposal C"
    );

    let _ = std::fs::remove_dir_all(&root);
}
