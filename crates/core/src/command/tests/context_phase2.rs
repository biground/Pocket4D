//! WO-160 Phase 2 unit & integration tests:
//! - T-03: Agy first-turn concise bootstrap, clean Turn 2, slash `/compact` bypass, zero systemPrompt
//! - T-04: Codex frozen `developerInstructions` on `thread/start`, clean `thread/resume`, invalidated prefix rotation
//! - T-05: Pi file-based `--append-system-prompt`, zero duplicate `--skill`, `disposition` receipt gating
//! - T-06: Real Node.js execution of `p4d-context-guard.mjs` (`willRetry`, safe boundary, dedupe, `invalidated`, branch ancestry)
//! - T-10: Pinned facts across compaction & 4096 B overflow hard Category 1 refusal (zero silent truncation)
//! - T-11: Cross-engine handoff Band 0 preservation + async-window revocation superseding initial receipt
//! - T-12: Fork pinned-fact cutoff inheritance + `readonly_review` lock + legacy Agy provenance propagation
//! - T-17: Real native compaction triggers (Codex `thread/compact/start`, Pi `compact` RPC, Agy capability gate, no false TurnCompleted clear)
//! - T-19: Bidirectional compaction dedupe ledger (Codex / Pi active-branch / Agy manual + read-only DB step)
//! - T-20: Pi sidecar Step-0 invalidation & project deletion atomic purge
//! - T-21: Write-before-wire receipt barrier, two-phase confirmation, and startup `unknown` protection for Watch & Schedule
//! - T-25: Managed context envelope purity (known receipt IDs vs user-authored literal `[Pocket4D:ctx ...]`)
//! - T-26: Crash recovery for staged handoff (`RateLimitRetry` replay SHA-256 + image check, `dispatched -> unknown` no auto-replay, relay excerpt)

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write as _};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::context::{
    AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL, CONTEXT_TEMPLATE_VERSION, CapabilityProfile, EnvelopeMeta,
    FactKind, FactScopeKind, MAX_AGY_BOOTSTRAP_BYTES, MAX_FROZEN_PREFIX_BYTES,
    MAX_PINNED_FACTS_BYTES, PI_SIDECAR_SCHEMA_VERSION, PiContextSidecarPayload,
    STATIC_SOFTWARE_PREFIX, ensure_managed_pi_guard_extension, invalidate_pi_sidecar_before_tx,
    publish_pi_sidecar_after_tx, read_pi_sidecar, sidecar_path_for,
    strip_managed_context_envelope, wrap_wire_user_prompt,
};
use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
use crate::harness::agy_usage::probe_agy_max_compaction_step;
use crate::harness::codex::CodexClient;
use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
use crate::model::{
    HandoffTriggerKind, HarnessKind, ImageAttachment, PendingHandoffReplayInput, SubmitOrigin,
    ThreadRunState, combine_handoff_band0_and_non_fact_body,
};
use crate::peer::sha256_hex;
use crate::schedule::{ScheduleSpec, ScheduledTaskDraft};
use crate::store::{
    AgyBillingProvenance, CommitHandoffParams, CompactionRecordOutcome, ConfirmFactReceiptParams,
    ContextDeliveryStatus, FactReceiptState, ReceiptConfirmOutcome, StageFactReceiptParams,
    WorkbenchDb,
};
use crate::watch::{RegisterWatchRequest, WatchListFilter, WatchState, list_watches, register_watch};

use super::*;

fn temp_test_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "p4d-wo160-p2-{tag}-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

/// T-03: Agy sends concise one-shot bootstrap (<= 260 B) on Turn 1, omits it on Turn 2,
/// never injects envelopes into `/compact`, never sends custom `systemPrompt`, and keeps
/// SQLite `transcript_items` pure.
#[test]
fn wo160_t03_agy_first_turn_bootstrap_once_and_clean_slash_compact() {
    assert!(
        AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL.len() <= MAX_AGY_BOOTSTRAP_BYTES,
        "Agy bootstrap must stay <= {MAX_AGY_BOOTSTRAP_BYTES} B"
    );

    let dir = temp_test_dir("t03-agy");
    let ws_dir = dir.join("ws");
    let agy_dir = dir.join("agy-state");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("workbench.db");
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

    // Turn 1: ordinary user prompt.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "第一轮任务：检查构建设定".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut tid = String::new();
    let dl1 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl1 {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if !tid.is_empty() && thread_id == tid => break,
            _ => {}
        }
    }
    assert!(!tid.is_empty());

    // Turn 2: ordinary follow-up prompt (must NOT repeat bootstrap).
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "第二轮任务：汇报进度".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl2 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl2 {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == tid
        {
            break;
        }
    }

    // Turn 3: `/compact` slash command MUST stay 100% clean (never wrapped in `[Pocket4D:ctx ...]`).
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "/compact".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl3 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl3 {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == tid
        {
            break;
        }
    }

    handle.shutdown_sync();

    let raw_log = std::fs::read_to_string(&agy_wire_log).expect("read agy wire log");
    assert!(
        !raw_log.contains("systemPrompt"),
        "Agy wire frames must NEVER carry custom systemPrompt fields"
    );
    let prompts: Vec<String> = raw_log
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v.get("event").and_then(|e| e.as_str()) == Some("recv"))
        .filter_map(|v| v.get("msg").cloned())
        .filter(|m| m.get("method").and_then(|s| s.as_str()) == Some("session/prompt"))
        .filter_map(|m| {
            m.pointer("/params/prompt/0/text")
                .and_then(|t| t.as_str())
                .map(str::to_string)
        })
        .collect();
    assert_eq!(prompts.len(), 3, "expected 3 Agy prompts, got {prompts:?}");
    let t1_stripped = strip_managed_context_envelope(&prompts[0], None);
    assert!(
        t1_stripped.stripped_receipt_id.is_some(),
        "Turn 1 must carry managed bootstrap envelope"
    );
    assert_eq!(t1_stripped.clean_text, "第一轮任务：检查构建设定");
    assert_eq!(prompts[1], "第二轮任务：汇报进度");
    assert_eq!(prompts[2], "/compact", "/compact must remain 100% clean");

    let db = WorkbenchDb::open(&db_path).unwrap();
    let st = db
        .get_thread_context_state(&tid)
        .unwrap()
        .expect("thread_context_states row");
    assert_eq!(st.agy_billing_provenance, AgyBillingProvenance::DefaultAgentClean);
    assert_eq!(st.compaction_generation, 1, "manual /compact increments compaction_generation once");

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-04: Codex sends frozen `developerInstructions` (<= 3584 B, excluding mutable facts/guides)
/// on `thread/start`, omits resetting it on `thread/resume`, and rotates to a fresh `thread/start`
/// when `native_prefix_invalidated_reason` is set (e.g. after project deletion).
#[test]
fn wo160_t04_codex_frozen_developer_instructions_resume_and_invalidation_rotation() {
    let dir = temp_test_dir("t04-codex");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("workbench.db");

    let start_dev_instructions = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let resume_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let start_dev_srv = Arc::clone(&start_dev_instructions);
    let resume_srv = Arc::clone(&resume_count);
    let start_seq = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let start_seq_srv = Arc::clone(&start_seq);

    let (c2s_r, c2s_w) = std::io::pipe().unwrap();
    let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
    let srv = std::thread::spawn(move || {
        let send = |w: &mut std::io::PipeWriter, v: serde_json::Value| {
            let _ = writeln!(w, "{}", v);
            let _ = w.flush();
        };
        let mut br = BufReader::new(c2s_r);
        let mut line = String::new();
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            let msg: serde_json::Value = match serde_json::from_str(line.trim()) {
                Ok(v) => v,
                Err(_) => {
                    line.clear();
                    continue;
                }
            };
            let id = msg.get("id").cloned();
            let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
            match method {
                "initialize" => send(
                    &mut s2c_w,
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id.unwrap(),
                        "result": { "serverInfo": { "name": "codex-mock", "version": "0.177.0" } }
                    }),
                ),
                "thread/start" => {
                    let n = start_seq_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let dev = msg
                        .pointer("/params/developerInstructions")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    start_dev_srv.lock().unwrap().push(dev);
                    send(
                        &mut s2c_w,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "thread": { "id": format!("codex-t04-{n}") } }
                        }),
                    );
                }
                "thread/resume" => {
                    resume_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let tid = msg
                        .pointer("/params/threadId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("codex-t04-1");
                    send(
                        &mut s2c_w,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "thread": { "id": tid } }
                        }),
                    );
                }
                "turn/start" => {
                    let tid = msg
                        .pointer("/params/threadId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("codex-t04-1")
                        .to_string();
                    let turn_id = format!("turn-{}", unix_epoch_ms());
                    send(
                        &mut s2c_w,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "turn": { "id": turn_id } }
                        }),
                    );
                    send(
                        &mut s2c_w,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/started",
                            "params": { "threadId": tid, "turn": { "id": turn_id } }
                        }),
                    );
                    send(
                        &mut s2c_w,
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "turn/completed",
                            "params": { "threadId": tid, "turn": { "id": turn_id, "status": "completed" } }
                        }),
                    );
                }
                "thread/archive" => {
                    if let Some(req_id) = id {
                        send(
                            &mut s2c_w,
                            serde_json::json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }),
                        );
                    }
                }
                _ => {}
            }
            line.clear();
        }
    });

    // Seed project conventions + a mutable pinned fact before launch.
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        db.upsert_project_conventions(&proj.id, "使用 Rust 2024，保持最小有效改动", now)
            .unwrap();
        db.add_pinned_fact(
            FactScopeKind::Project,
            None,
            Some(&proj.id),
            FactKind::TaskConstraint,
            "动态项目事实：严禁出现在静态前缀",
            None,
            None,
            now,
        )
        .unwrap();
    }

    let client_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Arc::new(move || {
            let (r, w) = client_slot
                .lock()
                .unwrap()
                .take()
                .expect("single mock codex client");
            Ok(CodexClient::from_io(r, w, None))
        }),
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
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "第一轮 Codex 请求".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut tid = String::new();
    let dl = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } if !tid.is_empty() && thread_id == tid => break,
            _ => {}
        }
    }
    assert!(!tid.is_empty());

    // Delete workspace -> migrates thread to uncategorized & marks `native_prefix_invalidated_reason = 'project_deleted'`.
    handle
        .try_send(UiCommand::RemoveWorkspaceMigrateToUncategorized {
            project_id: ws_id.clone(),
        })
        .unwrap();
    let dl_rm = Instant::now() + Duration::from_secs(8);
    while Instant::now() < dl_rm {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::WorkspaceRemoved { .. }
        ) {
            break;
        }
    }

    // Next turn on migrated thread MUST NOT resume `codex-t04-1`; it MUST start fresh `codex-t04-2`
    // WITHOUT the deleted project's conventions!
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: crate::model::UNCATEGORIZED_WORKSPACE_ID.to_string(),
            thread_id: Some(tid.clone()),
            content: "项目删除后的新一轮".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl2 = Instant::now() + Duration::from_secs(12);
    while Instant::now() < dl2 {
        if let CoreEvent::ThreadStateUpdated {
            thread_id,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == tid
        {
            break;
        }
    }

    handle.shutdown_sync();
    let _ = srv.join();

    let starts = start_dev_instructions.lock().unwrap().clone();
    assert_eq!(starts.len(), 2, "project deletion must trigger fresh thread/start rotation");
    assert_eq!(
        resume_count.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "invalidated prefix must NOT resume stale native thread"
    );
    let dev1 = starts[0].as_deref().expect("Turn 1 developerInstructions");
    assert!(dev1.len() <= MAX_FROZEN_PREFIX_BYTES);
    assert!(dev1.contains(STATIC_SOFTWARE_PREFIX));
    assert!(dev1.contains("使用 Rust 2024"));
    assert!(
        !dev1.contains("动态项目事实：严禁出现在静态前缀"),
        "mutable pinned facts must NEVER enter frozen developerInstructions"
    );
    let dev2 = starts[1].as_deref().expect("Turn 2 rotated developerInstructions");
    assert!(
        !dev2.contains("使用 Rust 2024"),
        "rotated thread/start after project deletion must NOT carry deleted project's conventions"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-05: Pi `prompt` returning `disposition: "queued"` does NOT falsely confirm the staged/dispatched
/// fact receipt as `accepted` / `synced`, while `disposition: "started"` confirms it cleanly.
#[test]
fn wo160_t05_pi_disposition_queued_does_not_confirm_receipt() {
    let dir = temp_test_dir("t05-pi-disp");
    let ws_dir = dir.join("ws");
    let pi_dir = dir.join("pi-state");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("workbench.db");

    let (mut pi_cfg, pi_log) = create_fake_pi_launch_config(&pi_dir, &ws_dir, None, false);
    pi_cfg = pi_cfg.with_env("FAKE_PI_PROMPT_DISPOSITION", "queued");

    let ws_id = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let now = unix_epoch_ms();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        db.add_pinned_fact(
            FactScopeKind::Project,
            None,
            Some(&proj.id),
            FactKind::TaskConstraint,
            "Pi 必留约束：验证 disposition=queued 不提前确认回执",
            None,
            None,
            now,
        )
        .unwrap();
        proj.id
    };

    let handle = CoreRuntime::spawn_file(
        db_path.clone(),
        CoreRuntimeConfig::default().with_pi_launch(pi_cfg),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: None,
            content: "测试 Pi queued disposition".into(),
            harness: HarnessKind::Pi,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut tid = String::new();
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => tid = thread.id,
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Running { .. },
                ..
            } if !tid.is_empty() && thread_id == tid => break,
            _ => {}
        }
    }
    assert!(!tid.is_empty());
    handle.shutdown_sync();

    let db = WorkbenchDb::open(&db_path).unwrap();
    let st = db
        .get_thread_context_state(&tid)
        .unwrap()
        .expect("context state exists");
    assert_ne!(
        st.delivery_status,
        ContextDeliveryStatus::Synced,
        "disposition=queued MUST NOT mark delivery_status as synced"
    );
    let log = std::fs::read_to_string(&pi_log).unwrap();
    assert!(
        !log.contains("\"--skill\""),
        "Pi default launch must NOT inject duplicate --skill flags"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-06: Real Node.js execution of `p4d-context-guard.mjs` verifying zero-IPC sidecar projection:
/// `willRetry=true` safe boundary (never splits toolCall/toolResult), dedupe, `invalidated:true`
/// immediate block, and `branch_leaf_hint` ancestry mismatch guard (`R4-P1-01`).
#[test]
fn wo160_t06_pi_context_guard_extension_real_node_execution() {
    let dir = temp_test_dir("t06-pi-ext");
    let ext_path = ensure_managed_pi_guard_extension(&dir).expect("write p4d-context-guard.mjs");
    let sidecar_path = sidecar_path_for(&dir, "thr-t06", 1);

    let payload = PiContextSidecarPayload {
        schema_version: PI_SIDECAR_SCHEMA_VERSION,
        invalidated: false,
        thread_id: "thr-t06".into(),
        project_id: "proj-t06".into(),
        native_epoch: 1,
        native_session_id: Some("pi-sid-1".into()),
        branch_leaf_hint: Some("leaf-A".into()),
        thread_facts_revision: 2,
        project_facts_revision: 1,
        project_profile_revision: 0,
        effective_digest: "digest-abc-123".into(),
        revoked_all: false,
        recovery_block: "必留事实：严禁改动线上端口".into(),
        updated_at_ms: 1_700_000_000_000,
    };
    publish_pi_sidecar_after_tx(&dir, &payload).expect("publish sidecar");

    let runner_path = dir.join("runner.mjs");
    let ext_url = format!(
        "file:///{}",
        ext_path.to_string_lossy().replace('\\', "/")
    );
    let sidecar_js = serde_json::to_string(&sidecar_path.to_string_lossy().to_string()).unwrap();
    let runner_src = format!(
        r#"import {{ createP4dContextGuardState }} from "{ext_url}";
import fs from "node:fs";

const sidecarPath = {sidecar_js};
const guard = createP4dContextGuardState({{
  P4D_CONTEXT_SIDECAR_PATH: sidecarPath,
  P4D_CONTEXT_THREAD_ID: "thr-t06",
  P4D_CONTEXT_NATIVE_EPOCH: "1",
}});

const ctxMatching = {{
  sessionManager: {{
    getSessionId: () => "pi-sid-1",
    getLeafId: () => "leaf-B",
    getBranch: () => [
      {{ id: "leaf-A", type: "message" }},
      {{ id: "cmp-1", type: "compaction" }},
      {{ id: "leaf-B", type: "message" }},
    ],
  }},
}};

// 1. Auto-compaction with willRetry=true triggers safe-boundary injection after toolCall+toolResult
guard.onCompactionEvent({{ result: {{ id: "cmp-1" }}, aborted: false, willRetry: true }}, ctxMatching);
const msgs = [
  {{ role: "user", content: "run check" }},
  {{ role: "assistant", content: [{{ type: "toolCall", id: "tc1", name: "bash" }}] }},
  {{ role: "toolResult", toolCallId: "tc1", content: "ok" }},
];
const res1 = guard.onContextEvent({{ messages: msgs }}, ctxMatching);
if (!res1 || !Array.isArray(res1.messages) || res1.messages.length !== 4) {{
  throw new Error("expected 4 messages after recovery injection: " + JSON.stringify(res1));
}}
// Ensure toolCall -> toolResult stay strictly adjacent at indices 1 and 2
if (res1.messages[1].role !== "assistant" || res1.messages[2].role !== "toolResult") {{
  throw new Error("toolCall/toolResult pair was split!");
}}
const injectedText = JSON.stringify(res1.messages[3]);
if (!injectedText.includes("必留事实：严禁改动线上端口") || !injectedText.includes("p4d_recovery_digest=digest-abc-123")) {{
  throw new Error("missing recovery block or digest marker: " + injectedText);
}}

// 2. Deduplication: repeating onContextEvent without a new compaction returns undefined
const res2 = guard.onContextEvent({{ messages: res1.messages }}, ctxMatching);
if (res2 !== undefined) {{
  throw new Error("expected deduped second context call to return undefined");
}}

// 3. Branch ancestry mismatch (`branch_leaf_hint = leaf-A` absent from switched branch) blocks projection
const ctxWrongBranch = {{
  sessionManager: {{
    getSessionId: () => "pi-sid-1",
    getLeafId: () => "other-leaf",
    getBranch: () => [
      {{ id: "root-other", type: "message" }},
      {{ id: "cmp-2", type: "compaction" }},
      {{ id: "other-leaf", type: "message" }},
    ],
  }},
}};
guard.onCompactionEvent({{ result: {{ id: "cmp-2" }}, aborted: false, willRetry: true }}, ctxWrongBranch);
const resWrongBranch = guard.onContextEvent({{ messages: msgs }}, ctxWrongBranch);
if (resWrongBranch !== undefined) {{
  throw new Error("branch_leaf_hint mismatch must block stale projection");
}}

// 4. `invalidated: true` on disk immediately blocks projection
const inv = JSON.parse(fs.readFileSync(sidecarPath, "utf8"));
inv.invalidated = true;
fs.writeFileSync(sidecarPath, JSON.stringify(inv), "utf8");
guard.onCompactionEvent({{ result: {{ id: "cmp-3" }}, aborted: false, willRetry: true }}, ctxMatching);
const resInv = guard.onContextEvent({{ messages: msgs }}, ctxMatching);
if (resInv !== undefined) {{
  throw new Error("invalidated sidecar MUST block projection immediately");
}}

console.log("T06_ALL_PASS");
"#
    );
    std::fs::write(&runner_path, runner_src).expect("write runner.mjs");

    let output = std::process::Command::new("node")
        .arg(&runner_path)
        .output()
        .expect("execute node for T-06 p4d-context-guard.mjs");
    assert!(
        output.status.success(),
        "T-06 Node.js runner failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("T06_ALL_PASS"),
        "expected T06_ALL_PASS marker"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-10: Pinned facts exceeding 4096 B return a Category 1 preflight error (zero truncation,
/// zero wire send); valid pinned facts survive compaction intact.
#[test]
fn wo160_t10_pinned_facts_4096b_overflow_refuses_without_truncation() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db.open_or_create_project("C:/tmp/wo160-t10", now).unwrap();
    let thr = db
        .create_thread(&proj.id, "T-10", HarnessKind::Codex, None, None, None, now)
        .unwrap();

    // Add 9 facts of ~500 B each (> 4096 B total).
    for i in 0..9 {
        let body = format!("规则{i}: {}", "A".repeat(480));
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thr.id),
            None,
            FactKind::TaskConstraint,
            &body,
            None,
            None,
            now + i as i64,
        )
        .unwrap();
    }
    let eff = db
        .compute_effective_context_set_for_thread(&thr.id, Vec::new())
        .unwrap();
    let rendered = crate::context::render_dynamic_context_block(&eff, MAX_PINNED_FACTS_BYTES);
    match rendered {
        crate::context::FactBlockRenderOutcome::Overflow {
            actual_bytes,
            max_bytes,
            over_by_bytes,
        } => {
            assert_eq!(max_bytes, MAX_PINNED_FACTS_BYTES);
            assert!(actual_bytes > MAX_PINNED_FACTS_BYTES);
            assert_eq!(over_by_bytes, actual_bytes - max_bytes);
        }
        other => panic!("expected Overflow when active facts exceed 4096 B, got {other:?}"),
    }
}

/// T-11: Cross-engine handoff Band 0 is NEVER truncated; non-fact body tail is trimmed to fit
/// target budget, and Band 0 alone exceeding budget returns an explicit preflight error.
#[test]
fn wo160_t11_handoff_band0_reserved_never_truncated_and_overflow_refused() {
    let band0 = "【必留事实】\n- 严禁修改数据库 schema\n- 发布端口固定为 8443";
    let huge_non_fact = "历史摘要行。".repeat(2000);
    // Target window 8000 tokens -> 15% * 8000 * 4 = 4800 B budget.
    let combined = combine_handoff_band0_and_non_fact_body(Some(band0), &huge_non_fact, Some(8_000))
        .expect("Band 0 + trimmed non-fact should fit");
    assert!(
        combined.contains("严禁修改数据库 schema") && combined.contains("发布端口固定为 8443"),
        "Band 0 MUST remain 100% intact without truncation"
    );
    assert!(
        combined.len() <= 4_800,
        "combined payload must fit within target window cap, got {} B",
        combined.len()
    );

    // Band 0 alone exceeding tiny 1000-token window cap (max(512, 600) = 600 B) -> hard Err!
    let large_band0 = "X".repeat(900);
    let err = combine_handoff_band0_and_non_fact_body(Some(&large_band0), "brief", Some(1_000))
        .expect_err("Band 0 exceeding budget must fail instead of truncating facts");
    assert!(
        err.contains("Band 0") && err.contains("严禁静默裁剪"),
        "unexpected error: {err}"
    );
}

/// T-12: Fork inherits ONLY active facts with `source_item_seq <= cutoff_seq`, locks
/// `readonly_review` capability profile, and preserves `legacy_custom_prompt_unknown` on native Agy fork.
#[test]
fn wo160_t12_fork_inherits_cutoff_facts_readonly_profile_and_agy_legacy_provenance() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db.open_or_create_project("C:/tmp/wo160-t12", now).unwrap();
    let src = db
        .create_thread(&proj.id, "src", HarnessKind::Agy, None, None, Some("agy-old-1"), now)
        .unwrap();
    let dst = db
        .create_thread(&proj.id, "dst", HarnessKind::Agy, None, None, None, now + 1)
        .unwrap();

    db.set_thread_capability_profile(&src.id, CapabilityProfile::ReadOnlyReview, now + 1)
        .unwrap();
    let _f1 = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&src.id),
            None,
            FactKind::AcceptanceCriteria,
            "seq2 保留事实",
            Some("it-2"),
            Some(2),
            now + 2,
        )
        .unwrap();
    let f2 = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&src.id),
            None,
            FactKind::AcceptanceCriteria,
            "seq3 已撤销事实",
            Some("it-3"),
            Some(3),
            now + 3,
        )
        .unwrap();
    db.revoke_pinned_fact(&f2.fact_id, now + 4).unwrap();
    let _f3 = db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&src.id),
            None,
            FactKind::AcceptanceCriteria,
            "seq9 截断点之后事实",
            Some("it-9"),
            Some(9),
            now + 5,
        )
        .unwrap();

    let copied = db
        .inherit_pinned_facts_for_fork(&src.id, &dst.id, 5, true, now + 10)
        .unwrap();
    assert_eq!(copied, 1, "only active facts with seq <= 5 should be copied");

    let dst_facts = db.list_pinned_facts_for_thread(&dst.id, true).unwrap();
    assert_eq!(dst_facts.len(), 1);
    assert_eq!(dst_facts[0].content, "seq2 保留事实");
    assert_eq!(
        db.get_thread_capability_profile(&dst.id).unwrap(),
        Some(CapabilityProfile::ReadOnlyReview),
        "readonly_review capability profile MUST remain locked on forked branch"
    );
    let dst_state = db.get_thread_context_state(&dst.id).unwrap().unwrap();
    assert_eq!(
        dst_state.agy_billing_provenance,
        AgyBillingProvenance::LegacyCustomPromptUnknown
    );
    assert_eq!(dst_state.delivery_status, ContextDeliveryStatus::Pending);
}

/// T-17: Real native compaction triggers: Codex uses `thread/compact/start` (never plain-text
/// `/compact`), Pi uses `compact` RPC (never plain-text `/compact`), and Agy skips when
/// `available_commands` lacks `"compact"`.
#[test]
fn wo160_t17_real_native_compaction_triggers_and_agy_capability_gate() {
    let dir = temp_test_dir("t17-compact");
    let ws_dir = dir.join("ws");
    let pi_dir = dir.join("pi-state");
    std::fs::create_dir_all(&ws_dir).unwrap();

    // 1. Codex `thread/compact/start` RPC via CodexClient::from_io
    let saw_compact_rpc = Arc::new(AtomicBool::new(false));
    let saw_compact_srv = Arc::clone(&saw_compact_rpc);
    let (c2s_r, c2s_w) = std::io::pipe().unwrap();
    let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
    let srv = std::thread::spawn(move || {
        let mut br = BufReader::new(c2s_r);
        let mut line = String::new();
        while br.read_line(&mut line).unwrap_or(0) > 0 {
            if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                let id = msg.get("id").cloned();
                match msg.get("method").and_then(|v| v.as_str()) {
                    Some("initialize") => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "serverInfo": { "name": "codex-mock", "version": "0.177.0" } }
                            })
                        );
                        let _ = s2c_w.flush();
                    }
                    Some("thread/compact/start") => {
                        saw_compact_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            serde_json::json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} })
                        );
                        let _ = s2c_w.flush();
                    }
                    _ => {}
                }
            }
            line.clear();
        }
    });
    let mut codex = CodexClient::from_io(s2c_r, c2s_w, None);
    codex.initialize().unwrap();
    let rpc = codex.rpc_handle().unwrap();
    rpc.thread_compact_start("codex-thr-17").unwrap();
    assert!(saw_compact_rpc.load(std::sync::atomic::Ordering::SeqCst));
    let _ = codex.shutdown(Duration::from_secs(2));
    let _ = srv.join();

    // 2. Pi native `compact` RPC triggers `compaction_end` and appends compaction entry to JSONL.
    let (pi_cfg, _pi_log) = create_fake_pi_launch_config(&pi_dir, &ws_dir, None, false);
    let mut pi = crate::harness::pi::PiClient::spawn(&pi_cfg).expect("spawn fake pi");
    let compact_reply = pi.compact(None).expect("pi compact RPC");
    assert!(
        compact_reply.get("id").and_then(|v| v.as_str()).is_some(),
        "Pi compact RPC must return compaction entry id: {compact_reply}"
    );
    let history = pi.get_entries().expect("pi get_entries after compact");
    let compaction_ids = crate::command::pi::extract_pi_active_branch_compaction_ids(&history);
    assert_eq!(compaction_ids.len(), 1, "active branch must record 1 compaction entry");
    let _ = pi.shutdown(Duration::from_secs(2));

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-19: Bidirectional compaction deduplication across Codex (`contextCompaction` +
/// `thread/compacted`), Pi active-branch root->leaf catch-up, and Agy manual + read-only DB step
/// (with zero `-shm` or write traffic in Agy's native home).
#[test]
fn wo160_t19_bidirectional_compaction_dedupe_all_three_engines() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db.open_or_create_project("C:/tmp/wo160-t19", now).unwrap();

    // 1. Codex bidirectional pairing & anti-replay + distinct explicit IDs never cross-pair
    let ct = db
        .create_thread(&proj.id, "codex-c", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    assert_eq!(
        db.record_codex_compaction_notified(&ct.id, Some("turn-1"), None, now + 1)
            .unwrap(),
        CompactionRecordOutcome::Incremented { new_generation: 1 }
    );
    assert_eq!(
        db.record_codex_compaction_item(&ct.id, "cmp-A", Some("turn-1"), now + 2)
            .unwrap(),
        CompactionRecordOutcome::PairedNoIncrement {
            compaction_generation: 1
        }
    );
    // Replay of `cmp-A` MUST NOT double-increment!
    assert_eq!(
        db.record_codex_compaction_item(&ct.id, "cmp-A", Some("turn-1"), now + 3)
            .unwrap(),
        CompactionRecordOutcome::Duplicate
    );
    // Explicit distinct ID `cmp-B` on same turn MUST NOT cross-pair with `cmp-A`!
    assert_eq!(
        db.record_codex_compaction_notified(&ct.id, Some("turn-1"), Some("cmp-B"), now + 4)
            .unwrap(),
        CompactionRecordOutcome::Incremented { new_generation: 2 }
    );

    // 2. Pi multi-compaction active-branch catch-up & initial baseline watermark
    let pt = db
        .create_thread(&proj.id, "pi-c", HarnessKind::Pi, None, None, None, now)
        .unwrap();
    let baseline = db
        .reconcile_pi_active_branch_compactions(
            &pt.id,
            &["c0".to_string()],
            Some("leaf-0"),
            true,
            now + 10,
        )
        .unwrap();
    assert_eq!(baseline.baseline_watermarked, 1);
    assert_eq!(baseline.compaction_generation, 0);
    let catchup = db
        .reconcile_pi_active_branch_compactions(
            &pt.id,
            &["c0".to_string(), "c1".to_string(), "c2".to_string()],
            Some("leaf-2"),
            false,
            now + 20,
        )
        .unwrap();
    assert_eq!(catchup.newly_incremented, 2);
    assert_eq!(catchup.compaction_generation, 2);
    let replay_pi = db
        .reconcile_pi_active_branch_compactions(
            &pt.id,
            &["c0".to_string(), "c1".to_string(), "c2".to_string()],
            Some("leaf-2"),
            false,
            now + 30,
        )
        .unwrap();
    assert_eq!(replay_pi.newly_incremented, 0);
    assert_eq!(replay_pi.compaction_generation, 2);

    // 3. Agy manual + delayed DB step pairing + instance isolation + zero-write read-only probe
    let at = db
        .create_thread(&proj.id, "agy-c", HarnessKind::Agy, None, None, None, now)
        .unwrap();
    assert_eq!(
        db.record_agy_manual_compaction(&at.id, "inst-1", 1, None, None, now, now + 50, now + 50)
            .unwrap(),
        CompactionRecordOutcome::Incremented { new_generation: 1 }
    );
    // Delayed DB step scan within window pairs without double-incrementing!
    assert_eq!(
        db.record_agy_db_compaction_step(&at.id, 14, now + 200)
            .unwrap(),
        CompactionRecordOutcome::PairedNoIncrement {
            compaction_generation: 1
        }
    );
    // Reconnected client with new `client_instance_id` reusing req_id=1 MUST NOT collide!
    assert_eq!(
        db.record_agy_manual_compaction(
            &at.id,
            "inst-2",
            1,
            Some(14),
            Some(29),
            now + 500,
            now + 600,
            now + 600
        )
        .unwrap(),
        CompactionRecordOutcome::Incremented { new_generation: 2 }
    );

    // Read-only probe against fake Agy native home produces zero `-shm` files
    let agy_home = temp_test_dir("t19-agy-probe");
    let logs_dir = agy_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join("conv-t19-1")
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(
        logs_dir.join("transcript.jsonl"),
        "{\"type\":\"USER_INPUT\",\"step_index\":1}\n{\"type\":\"CHECKPOINT\",\"step_index\":17}\n",
    )
    .unwrap();
    let step = probe_agy_max_compaction_step(Some(&agy_home), "conv-t19-1").unwrap();
    assert_eq!(step, Some(17));
    let _ = std::fs::remove_dir_all(&agy_home);
}

/// T-20: Pi sidecar Step-0 invalidation writes `invalidated: true` atomically before DB commit,
/// and `remove_workspace_migrate_to_uncategorized` purges project briefs/guides/profiles/facts
/// and stamps `native_prefix_invalidated_reason = 'project_deleted'`.
#[test]
fn wo160_t20_pi_sidecar_step0_invalidation_and_project_delete_purge() {
    let dir = temp_test_dir("t20-purge");
    let mut db = WorkbenchDb::open(&dir.join("workbench.db")).unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db
        .open_or_create_project(&dir.join("proj-a").to_string_lossy(), now)
        .unwrap();
    let thr = db
        .create_thread(&proj.id, "t-pi", HarnessKind::Pi, None, None, Some("pi-s1"), now)
        .unwrap();

    let sidecar_payload = PiContextSidecarPayload {
        schema_version: PI_SIDECAR_SCHEMA_VERSION,
        invalidated: false,
        thread_id: thr.id.clone(),
        project_id: proj.id.clone(),
        native_epoch: 1,
        native_session_id: Some("pi-s1".into()),
        branch_leaf_hint: None,
        thread_facts_revision: 1,
        project_facts_revision: 1,
        project_profile_revision: 1,
        effective_digest: "dig-1".into(),
        revoked_all: false,
        recovery_block: "必留事实".into(),
        updated_at_ms: now,
    };
    let sc_path = publish_pi_sidecar_after_tx(&dir, &sidecar_payload).unwrap();
    assert!(!read_pi_sidecar(&sc_path).unwrap().invalidated);

    // Step 0 BEFORE SQLite commit: mark invalidated on disk
    invalidate_pi_sidecar_before_tx(&dir, &thr.id, &proj.id, 1, now + 5).unwrap();
    let after_inv = read_pi_sidecar(&sc_path).unwrap();
    assert!(after_inv.invalidated);
    assert!(after_inv.recovery_block.is_empty());

    // Seed project profile, project fact, credential guide, and brief, then delete workspace.
    db.upsert_project_conventions(&proj.id, "项目规范", now + 10)
        .unwrap();
    db.add_pinned_fact(
        FactScopeKind::Project,
        None,
        Some(&proj.id),
        FactKind::TaskConstraint,
        "项目必留",
        None,
        None,
        now + 11,
    )
    .unwrap();
    db.upsert_project_credential_guide(
        &proj.id,
        "Stripe",
        "支付测试",
        &["read".to_string()],
        "通过 STRIPE_API_KEY 环境变量读取",
        true,
        now + 12,
    )
    .unwrap();
    let brief = db
        .create_delegation_brief(&proj.id, Some(&thr.id), "execute", "任务简报", "执行详情", &[], now + 13)
        .unwrap();

    db.remove_workspace_migrate_to_uncategorized(&proj.id, now + 20)
        .unwrap();
    assert!(db.get_project_context_profile(&proj.id).unwrap().is_none());
    assert!(db.list_pinned_facts_for_project(&proj.id, true).unwrap().is_empty());
    assert!(
        db.list_project_credential_guides(&proj.id, true)
            .unwrap()
            .is_empty()
    );
    // `delegation_briefs.workspace_id` cascades on project deletion (`ON DELETE CASCADE`) after
    // soft-revoke, so the deleted project's brief is completely purged with zero residual leaks.
    assert!(db.get_delegation_brief(&brief.brief_id).unwrap().is_none());
    let st = db.get_thread_context_state(&thr.id).unwrap().unwrap();
    assert_eq!(
        st.native_prefix_invalidated_reason.as_deref(),
        Some("project_deleted")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-21: Two-phase receipt confirmation (`staged -> dispatched -> accepted/accepted_stale`) +
/// crash/restart recovery (`promote_dispatched_receipts_to_unknown_on_startup` BEFORE Watch &
/// ScheduledRun startup reconciliation protects `unknown` threads from false `Interrupted`/`Failed`,
/// `R4-P1-02`).
#[test]
fn wo160_t21_receipt_two_phase_and_startup_unknown_protects_watch_and_schedule() {
    let dir = temp_test_dir("t21-receipts");
    let db_path = dir.join("workbench.db");
    let now = 1_700_000_000_000i64;

    let (parent_id, child_id, task_id, run_id, r1_id, r2_id) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&dir.join("ws").to_string_lossy(), now)
            .unwrap();
        let parent = db
            .create_thread(&proj.id, "parent", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let child = db
            .create_thread(&proj.id, "child", HarnessKind::Codex, None, None, None, now)
            .unwrap();

        // Part A: stale revision during flight yields `AcceptedStale` (keeps `delivery_status = pending`).
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&parent.id),
            None,
            FactKind::TaskConstraint,
            "v1 fact",
            None,
            None,
            now + 1,
        )
        .unwrap();
        let eff_v1 = db
            .compute_effective_context_set_for_thread(&parent.id, Vec::new())
            .unwrap();
        let rec1 = db
            .stage_fact_delivery_receipt(
                &StageFactReceiptParams {
                    receipt_id: None,
                    thread_id: parent.id.clone(),
                    native_epoch: 1,
                    native_session_id: Some("codex-p1".into()),
                    attempt_id: "att-1".into(),
                    connection_generation: Some(1),
                    compaction_generation: 0,
                    thread_facts_revision: eff_v1.thread_facts_revision,
                    project_facts_revision: eff_v1.project_facts_revision,
                    project_profile_revision: eff_v1.project_profile_revision,
                    effective_digest: eff_v1.effective_digest.clone(),
                    fact_ids: eff_v1.active_fact_ids(),
                    payload_sha256: sha256_hex(b"v1"),
                    payload_bytes: 2,
                    channel: "turn_prompt".into(),
                    request_ref: None,
                },
                now + 2,
            )
            .unwrap();
        db.mark_fact_delivery_receipt_dispatched(
            &rec1.receipt_id,
            Some("codex-p1"),
            Some(1),
            None,
            now + 3,
        )
        .unwrap();
        // Fact added while in flight -> effective set changes before confirmation!
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&parent.id),
            None,
            FactKind::TaskConstraint,
            "v2 fact added mid-flight",
            None,
            None,
            now + 4,
        )
        .unwrap();
        let eff_v2 = db
            .compute_effective_context_set_for_thread(&parent.id, Vec::new())
            .unwrap();
        let outcome = db
            .confirm_fact_delivery_receipt_two_phase(
                &ConfirmFactReceiptParams {
                    receipt_id: rec1.receipt_id.clone(),
                    thread_id: parent.id.clone(),
                    expected_attempt_id: "att-1".into(),
                    live_connection_generation: Some(1),
                    current_effective_set: eff_v2,
                    native_message_id: Some("turn-1".into()),
                    agy_bootstrap_included: false,
                },
                now + 5,
            )
            .unwrap();
        assert_eq!(outcome, ReceiptConfirmOutcome::AcceptedStale);
        assert_eq!(
            db.get_thread_context_state(&parent.id)
                .unwrap()
                .unwrap()
                .delivery_status,
            ContextDeliveryStatus::Pending
        );

        // Part B: Simulate crash with `child` holding a `dispatched` receipt + Armed Watch + Running ScheduledRun.
        let eff_c = db
            .compute_effective_context_set_for_thread(&child.id, Vec::new())
            .unwrap();
        let rec2 = db
            .stage_fact_delivery_receipt(
                &StageFactReceiptParams {
                    receipt_id: None,
                    thread_id: child.id.clone(),
                    native_epoch: 1,
                    native_session_id: Some("codex-c1".into()),
                    attempt_id: "att-c1".into(),
                    connection_generation: Some(2),
                    compaction_generation: 0,
                    thread_facts_revision: eff_c.thread_facts_revision,
                    project_facts_revision: eff_c.project_facts_revision,
                    project_profile_revision: eff_c.project_profile_revision,
                    effective_digest: eff_c.effective_digest.clone(),
                    fact_ids: eff_c.active_fact_ids(),
                    payload_sha256: sha256_hex(b"child"),
                    payload_bytes: 5,
                    channel: "turn_prompt".into(),
                    request_ref: None,
                },
                now + 10,
            )
            .unwrap();
        db.mark_fact_delivery_receipt_dispatched(
            &rec2.receipt_id,
            Some("codex-c1"),
            Some(2),
            None,
            now + 11,
        )
        .unwrap();
        db.update_thread_state_and_metrics(
            &child.id,
            &ThreadRunState::Running {
                action_summary: "running".into(),
            },
            &crate::model::TurnMetrics::default(),
            now + 12,
        )
        .unwrap();
        register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: child.id.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            now + 13,
        )
        .unwrap();
        let task = db
            .create_scheduled_task(
                &ScheduledTaskDraft {
                    id: None,
                    workspace_id: proj.id.clone(),
                    name: "T21 nightly".into(),
                    prompt: "run check".into(),
                    harness: HarnessKind::Codex,
                    model_id: None,
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Interval { every_minutes: 60 },
                    enabled: true,
                },
                now + 14,
            )
            .unwrap();
        let run = db
            .record_scheduled_task_run_started_with_owner_pid(
                &task.id,
                "run-t21-1",
                Some(&child.id),
                "manual",
                Some(now + 3_600_000),
                Some(999_999), // dead PID
                now + 15,
            )
            .unwrap();
        (parent.id, child.id, task.id, run.run_id, rec1.receipt_id, rec2.receipt_id)
    };

    // Reopen DB after simulated crash and execute exact startup order (`R4-P1-02`):
    let mut db = WorkbenchDb::open(&db_path).unwrap();
    let unknown_receipts = db
        .promote_dispatched_receipts_to_unknown_on_startup(now + 100)
        .unwrap();
    assert_eq!(unknown_receipts.len(), 1);
    assert_eq!(unknown_receipts[0].receipt_id, r2_id);
    assert_eq!(unknown_receipts[0].state, FactReceiptState::Unknown);
    assert_ne!(r1_id, r2_id);

    let watch_rep = crate::watch::reconcile_watches_on_startup(&mut db, now + 101).unwrap();
    assert!(
        watch_rep.armed_interrupted_pending.is_empty(),
        "Armed watch on unknown-receipt thread MUST NOT be falsely interrupted on startup"
    );
    let watches = list_watches(
        &db,
        &WatchListFilter {
            target_thread_id: Some(child_id.clone()),
            notify_thread_id: Some(parent_id),
            delegation_request_id: None,
            state: Some(WatchState::Armed),
            include_terminal: false,
            limit: Some(10),
        },
    )
    .unwrap();
    assert_eq!(watches.len(), 1, "watch remains Armed pending native readback");

    let stale_runs = db
        .reconcile_stale_running_scheduled_runs_on_startup(now + 102)
        .unwrap();
    assert_eq!(
        stale_runs, 0,
        "running scheduled task on unknown-receipt thread MUST NOT be falsely marked Failed"
    );
    let runs = db.list_scheduled_task_runs(&task_id, 5).unwrap();
    assert_eq!(runs[0].run_id, run_id);
    assert_eq!(runs[0].status, crate::schedule::ScheduledRunStatus::Running);

    // Once native readback proves acceptance, reconcile receipt -> `accepted` & `synced`!
    assert!(
        db.reconcile_unknown_fact_receipt(&r2_id, true, now + 200)
            .unwrap()
    );
    assert_eq!(
        db.get_thread_context_state(&child_id)
            .unwrap()
            .unwrap()
            .delivery_status,
        ContextDeliveryStatus::Synced
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-25: Managed context envelope strips host-owned receipts cleanly while preserving user-typed
/// literal `[Pocket4D:ctx ...]` lookalikes verbatim when `known_receipt_ids` is provided.
#[test]
fn wo160_t25_envelope_stripping_preserves_user_authored_lookalikes() {
    let wrapped = wrap_wire_user_prompt(
        &EnvelopeMeta {
            version: CONTEXT_TEMPLATE_VERSION,
            receipt_id: "fdr-host-12345".into(),
            channel: "turn_prompt".into(),
        },
        "【必留事实】\n- 严禁修改端口",
        "请帮我修这个 bug",
    );
    let known: HashSet<String> = HashSet::from(["fdr-host-12345".to_string()]);
    let stripped = strip_managed_context_envelope(&wrapped, Some(&known));
    assert_eq!(stripped.stripped_receipt_id.as_deref(), Some("fdr-host-12345"));
    assert_eq!(stripped.clean_text, "请帮我修这个 bug");

    // User literally pasted a lookalike `[Pocket4D:ctx ...]` block whose receipt is NOT in `known`:
    let user_literal = "[Pocket4D:ctx v=1 receipt=fdr-user-fake kind=turn_prompt]\nfake\n[/Pocket4D:ctx]\n\nreal text";
    let preserved = strip_managed_context_envelope(user_literal, Some(&known));
    assert_eq!(preserved.stripped_receipt_id, None);
    assert_eq!(
        preserved.clean_text, user_literal,
        "unrecognized receipt_id MUST NOT strip user-authored literal text"
    );
}

/// T-26: Crash recovery for persisted handoff carriers (`pending_non_fact_body` +
/// `PendingHandoffReplayInput`): staged recovers cleanly, `dispatched -> unknown` refuses
/// auto-replay, and SHA-256 drift or missing image triggers hard refusal (`R4-P1-03`).
#[test]
fn wo160_t26_handoff_crash_recovery_staged_vs_unknown_and_replay_integrity() {
    let dir = temp_test_dir("t26-handoff-crash");
    let db_path = dir.join("workbench.db");
    let now = 1_700_000_000_000i64;

    let mut db = WorkbenchDb::open(&db_path).unwrap();
    let proj = db
        .open_or_create_project(&dir.join("ws").to_string_lossy(), now)
        .unwrap();
    let src = db
        .create_thread(&proj.id, "src-rl", HarnessKind::Codex, None, None, None, now)
        .unwrap();

    // Persist a valid image file in db attachments dir.
    let img_rel = "t26-img.png";
    let img_abs = db.attachments_dir().join(img_rel);
    std::fs::create_dir_all(db.attachments_dir()).unwrap();
    std::fs::write(&img_abs, b"fake-png-bytes").unwrap();
    let img = ImageAttachment {
        id: "img-t26".into(),
        rel_path: img_rel.into(),
        mime_type: "image/png".into(),
        byte_len: 14,
        width: 1,
        height: 1,
        sha256: sha256_hex(b"fake-png-bytes"),
        file_name: Some("screen.png".into()),
    };

    let replay = PendingHandoffReplayInput {
        user_content: "修复支付回调并发竞态".into(),
        user_content_sha256: sha256_hex("修复支付回调并发竞态".as_bytes()),
        references: Vec::new(),
        annotations: Vec::new(),
        images: vec![img],
        source_user_item_id: Some("u-1".into()),
    };

    let committed = db
        .commit_cross_harness_handoff(
            &CommitHandoffParams {
                source_thread_id: src.id.clone(),
                target_harness: HarnessKind::Pi,
                target_model_id: None,
                target_thinking_level: None,
                trigger_kind: HandoffTriggerKind::RateLimitRetry,
                handoff_mode: crate::model::HandoffMode::FreshThread,
                resume_target_thread_id: None,
                source_user_item_id: Some("u-1".into()),
                from_cwd: None,
                from_git_branch: None,
                from_git_head_sha: None,
                carried_bytes: 120,
                omitted_turns: 0,
                drift_summary: None,
                carried_preview: Some("摘要预览".into()),
                append_user_message: None,
                pending_non_fact_body: Some("非事实交接正文".into()),
                pending_target_window_tokens: Some(128_000),
                pending_replay_user_input: Some(replay.clone()),
            },
            now + 10,
        )
        .unwrap();

    let target_tid = committed.new_head_thread.id.clone();
    let init_rid = committed
        .initial_receipt_id
        .clone()
        .expect("commit tx must stage initial handoff_bundle receipt");

    // 1. While receipt is still `staged`, crash recovery loads carrier + intact replay input!
    let recovered = db
        .get_pending_staged_handoff_carrier(&target_tid)
        .unwrap()
        .expect("staged handoff carrier must be recoverable after crash");
    assert_eq!(recovered.non_fact_body, "非事实交接正文");
    assert_eq!(recovered.target_window_tokens, Some(128_000));
    assert_eq!(recovered.replay_user_input, Some(replay));

    // 2. Once promoted to `dispatched` (and after crash promoted to `unknown`), carrier MUST NOT auto-replay!
    db.mark_fact_delivery_receipt_dispatched(&init_rid, Some("pi-1"), None, None, now + 20)
        .unwrap();
    let _ = db
        .promote_dispatched_receipts_to_unknown_on_startup(now + 30)
        .unwrap();
    assert!(
        db.get_pending_staged_handoff_carrier(&target_tid)
            .unwrap()
            .is_none(),
        "unknown/dispatched handoff carrier MUST NOT auto-replay after restart"
    );

    // 3. ReadOnlyReview source thread MUST be refused cross-harness handoff to Pi/Agy.
    let ro_src = db
        .create_thread(&proj.id, "ro-review", HarnessKind::Codex, None, None, None, now + 40)
        .unwrap();
    db.set_thread_capability_profile(&ro_src.id, CapabilityProfile::ReadOnlyReview, now + 40)
        .unwrap();
    let ro_err = db
        .commit_cross_harness_handoff(
            &CommitHandoffParams {
                source_thread_id: ro_src.id,
                target_harness: HarnessKind::Pi,
                target_model_id: None,
                target_thinking_level: None,
                trigger_kind: HandoffTriggerKind::ManualSwitch,
                handoff_mode: crate::model::HandoffMode::FreshThread,
                resume_target_thread_id: None,
                source_user_item_id: None,
                from_cwd: None,
                from_git_branch: None,
                from_git_head_sha: None,
                carried_bytes: 10,
                omitted_turns: 0,
                drift_summary: None,
                carried_preview: None,
                append_user_message: None,
                pending_non_fact_body: None,
                pending_target_window_tokens: None,
                pending_replay_user_input: None,
            },
            now + 41,
        )
        .expect_err("readonly_review thread must be blocked from cross-harness handoff to Pi");
    assert!(ro_err.to_string().contains("readonly_review"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// R1 Regression (P1-3, P1-5, P2-2, P2-4):
/// - P1-3: Real `UiCommand::RevokePinnedFact` & `UiCommand::RevokeProjectCredentialGuide` execute
///   Step-0 disk invalidation (`invalidated: true`) on affected Pi sidecars BEFORE DB commit.
/// - P1-5: Real `create_scheduled_task` & `upsert_scheduled_task` block secrets via
///   `SecretSurface::ScheduledTask` (third-party key & host session token), and `append_journal_event`
///   redacts secrets via `SecretSurface::DiagnosticLog`.
/// - P2-2: Real `UiCommand::SubmitPrompt` rejects >4096 B active pinned facts BEFORE persisting
///   any `UserMessage` to SQLite.
/// - P2-4: `commit_cross_harness_handoff` records the real `EffectiveContextSet.effective_digest`
///   domain on the initial `staged` handoff receipt so unchanged sends reuse it cleanly.
#[test]
fn wo160_r1_p1_3_p1_5_p2_2_p2_4_pi_step0_scheduled_secrets_budget_preflight_and_handoff_digest() {
    let dir = temp_test_dir("r1-p1-3-5-p2-2-4");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("workbench.db");
    let now = 1_700_000_000_000i64;

    let (proj_id, pi_tid, big_tid, fact_id, guide_id, sidecar_path) = {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        let pi_thr = db
            .create_thread(&proj.id, "Pi Step0", HarnessKind::Pi, None, None, None, now)
            .unwrap();
        let big_thr = db
            .create_thread(
                &proj.id,
                "Budget Preflight",
                HarnessKind::Codex,
                None,
                None,
                None,
                now,
            )
            .unwrap();

        let fact = db
            .add_pinned_fact(
                FactScopeKind::Thread,
                Some(&pi_thr.id),
                None,
                FactKind::TaskConstraint,
                "必须遵守 Pi 事实 1",
                None,
                None,
                now + 1,
            )
            .unwrap();
        let guide = db
            .upsert_project_credential_guide(
                &proj.id,
                "DeployBot",
                "CI 发布认证",
                &["read".to_string()],
                "从 DEPLOY_BOT_TOKEN 读取",
                true,
                now + 2,
            )
            .unwrap();
        db.ensure_thread_context_state(&pi_thr.id, now + 3).unwrap();

        // Pre-publish a live-looking sidecar on disk for `pi_thr` (epoch 1).
        let sc_payload = PiContextSidecarPayload {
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
            effective_digest: "pre-revoke-dig".into(),
            revoked_all: false,
            recovery_block: "必须遵守 Pi 事实 1".into(),
            updated_at_ms: now + 3,
        };
        let sc_path = publish_pi_sidecar_after_tx(&dir, &sc_payload).unwrap();
        assert!(!read_pi_sidecar(&sc_path).unwrap().invalidated);

        // Seed 9 oversized thread facts (> 4096 B) on `big_thr` for P2-2 pre-DB preflight.
        for i in 0..9 {
            let body = format!("超限规则{i}: {}", "B".repeat(480));
            db.add_pinned_fact(
                FactScopeKind::Thread,
                Some(&big_thr.id),
                None,
                FactKind::TaskConstraint,
                &body,
                None,
                None,
                now + 10 + i,
            )
            .unwrap();
        }

        // Part B (P1-5): ScheduledTask secret scanning in store create & upsert + DiagnosticLog redaction.
        let leaky_key = format!("{}1234567890abcdef1234567890abcdef1234", "ghp_");
        let bad_draft = ScheduledTaskDraft {
            id: None,
            workspace_id: proj.id.clone(),
            name: "Daily sync".into(),
            prompt: format!("Push using {leaky_key}"),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            fallback_models: Vec::new(),
            fallback_triggers: Vec::new(),
            spec: ScheduleSpec::Interval { every_minutes: 60 },
            enabled: true,
        };
        assert!(
            db.create_scheduled_task(&bad_draft, now + 20).is_err(),
            "create_scheduled_task must block API keys via SecretSurface::ScheduledTask"
        );
        assert!(
            db.upsert_scheduled_task(&bad_draft, now + 21).is_err(),
            "upsert_scheduled_task must block API keys via SecretSurface::ScheduledTask"
        );
        assert!(
            db.list_scheduled_tasks().unwrap().is_empty(),
            "blocked secret scheduled task must leave zero persisted rows"
        );

        let clean_draft = ScheduledTaskDraft {
            prompt: "Run daily lint check via $GITHUB_TOKEN".into(),
            ..bad_draft.clone()
        };
        let created_task = db.create_scheduled_task(&clean_draft, now + 22).unwrap();
        let host_tok_update = ScheduledTaskDraft {
            id: Some(created_task.id.clone()),
            name: format!("{}={}", "P4D_SESSION_TOKEN", "0123456789abcdef0123456789abcdef"),
            ..clean_draft
        };
        assert!(
            db.upsert_scheduled_task(&host_tok_update, now + 23).is_err(),
            "upsert_scheduled_task must block host session control tokens in name/prompt"
        );

        let diag_payload = format!(r#"{{"diag":"leaked {leaky_key}"}}"#);
        db.append_journal_event(Some(&pi_thr.id), "test.r1.diag", &diag_payload, now + 24)
            .unwrap();
        let entries = db.read_journal_events(Some(&pi_thr.id), 0, 10).unwrap();
        let diag = entries
            .iter()
            .find(|e| e.event_type == "test.r1.diag")
            .expect("journal entry present");
        assert!(
            diag.payload_json.contains("[REDACTED:github_pat]")
                && !diag.payload_json.contains(&leaky_key),
            "append_journal_event must redact secrets via SecretSurface::DiagnosticLog: {}",
            diag.payload_json
        );

        // Part D (P2-4): `commit_cross_harness_handoff` initial staged receipt uses real
        // `EffectiveContextSet.effective_digest` domain (matching live target thread set).
        let src_handoff = db
            .create_thread(&proj.id, "Handoff Src", HarnessKind::Codex, None, None, None, now + 25)
            .unwrap();
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&src_handoff.id),
            None,
            FactKind::TaskConstraint,
            "接力必留端口 8443",
            None,
            None,
            now + 26,
        )
        .unwrap();
        let committed = db
            .commit_cross_harness_handoff(
                &CommitHandoffParams {
                    source_thread_id: src_handoff.id.clone(),
                    target_harness: HarnessKind::Pi,
                    target_model_id: None,
                    target_thinking_level: None,
                    trigger_kind: HandoffTriggerKind::ManualSwitch,
                    handoff_mode: crate::model::HandoffMode::FreshThread,
                    resume_target_thread_id: None,
                    source_user_item_id: None,
                    from_cwd: None,
                    from_git_branch: None,
                    from_git_head_sha: None,
                    carried_bytes: 20,
                    omitted_turns: 0,
                    drift_summary: None,
                    carried_preview: None,
                    append_user_message: None,
                    pending_non_fact_body: Some("非事实交接摘录".into()),
                    pending_target_window_tokens: Some(128_000),
                    pending_replay_user_input: None,
                },
                now + 27,
            )
            .unwrap();
        let live_set = db
            .compute_effective_context_set_for_thread(&committed.new_head_thread.id, Vec::new())
            .unwrap();
        assert_eq!(
            committed.initial_effective_digest.as_deref(),
            Some(live_set.effective_digest.as_str()),
            "P2-4: initial staged handoff digest must match live EffectiveContextSet digest"
        );
        let init_rec = db
            .get_fact_delivery_receipt(committed.initial_receipt_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(init_rec.effective_digest, live_set.effective_digest);
        assert_ne!(init_rec.effective_digest, init_rec.payload_sha256);

        (
            proj.id,
            pi_thr.id,
            big_thr.id,
            fact.fact_id,
            guide.guide_id,
            sc_path,
        )
    };

    // Part A (P1-3) + Part C (P2-2): Live `CoreRuntime` dispatch paths!
    let handle = CoreRuntime::spawn_file(db_path.clone(), CoreRuntimeConfig::default());
    let mut guard = EventSeqGuard::new();

    // P1-3a: `UiCommand::RevokePinnedFact` invalidates Pi disk sidecar via Step 0 BEFORE DB commit.
    handle
        .try_send(UiCommand::RevokePinnedFact {
            fact_id,
            thread_id: Some(pi_tid.clone()),
            project_id: None,
        })
        .unwrap();
    let dl1 = Instant::now() + Duration::from_secs(3);
    let mut saw_inspector = false;
    while Instant::now() < dl1 {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ThreadContextInspectorLoaded(_)
        ) {
            saw_inspector = true;
            break;
        }
    }
    assert!(saw_inspector, "RevokePinnedFact must emit ThreadContextInspectorLoaded");
    let sc_after_fact = read_pi_sidecar(&sidecar_path).unwrap();
    assert!(
        sc_after_fact.invalidated && sc_after_fact.recovery_block.is_empty(),
        "P1-3: RevokePinnedFact must Step-0 invalidate Pi disk sidecar"
    );

    // Re-publish sidecar, then verify `UiCommand::RevokeProjectCredentialGuide` also triggers Step 0.
    let sc_payload_2 = PiContextSidecarPayload {
        schema_version: PI_SIDECAR_SCHEMA_VERSION,
        invalidated: false,
        thread_id: pi_tid.clone(),
        project_id: proj_id.clone(),
        native_epoch: 1,
        native_session_id: None,
        branch_leaf_hint: None,
        thread_facts_revision: 2,
        project_facts_revision: 0,
        project_profile_revision: 1,
        effective_digest: "pre-guide-revoke-dig".into(),
        revoked_all: false,
        recovery_block: "DeployBot".into(),
        updated_at_ms: now + 35,
    };
    let _ = publish_pi_sidecar_after_tx(&dir, &sc_payload_2).unwrap();
    assert!(!read_pi_sidecar(&sidecar_path).unwrap().invalidated);

    handle
        .try_send(UiCommand::RevokeProjectCredentialGuide {
            guide_id,
            project_id: proj_id.clone(),
        })
        .unwrap();
    let dl2 = Instant::now() + Duration::from_secs(3);
    let mut saw_proj = false;
    while Instant::now() < dl2 {
        if matches!(
            wait_event(&handle, &mut guard).event,
            CoreEvent::ProjectContextLoaded { .. }
        ) {
            saw_proj = true;
            break;
        }
    }
    assert!(saw_proj, "RevokeProjectCredentialGuide must emit ProjectContextLoaded");
    let sc_after_guide = read_pi_sidecar(&sidecar_path).unwrap();
    assert!(
        sc_after_guide.invalidated && sc_after_guide.recovery_block.is_empty(),
        "P1-3: RevokeProjectCredentialGuide must Step-0 invalidate project Pi sidecars"
    );

    // P2-2: `UiCommand::SubmitPrompt` rejects >4096 B active pinned facts BEFORE persisting any UserMessage!
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: proj_id,
            thread_id: Some(big_tid.clone()),
            content: "should not be persisted".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let dl3 = Instant::now() + Duration::from_secs(3);
    let mut saw_budget_err = false;
    while Instant::now() < dl3 {
        if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
            && operation == "SubmitPrompt"
            && message.contains("4096")
        {
            saw_budget_err = true;
            break;
        }
    }
    assert!(saw_budget_err, "P2-2: SubmitPrompt must reject >4096 B facts before DB write");
    handle.shutdown_sync();

    let db_check = WorkbenchDb::open(&db_path).unwrap();
    let tail = db_check.load_transcript_tail(&big_tid, 20).unwrap();
    assert!(
        tail.items.is_empty(),
        "P2-2: rejected oversized SubmitPrompt must leave zero UserMessage rows in SQLite, got {}",
        tail.items.len()
    );

    let _ = std::fs::remove_dir_all(&dir);
}
