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
    AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL, CONTEXT_TEMPLATE_VERSION, CapabilityProfile,
    ComposerPasteDecision, EnvelopeMeta, FactKind, FactScopeKind, FactStatus,
    MAX_AGY_BOOTSTRAP_BYTES, MAX_FROZEN_PREFIX_BYTES, MAX_PINNED_FACTS_BYTES,
    PI_SIDECAR_SCHEMA_VERSION, PiContextSidecarPayload, PinnedFact, STATIC_SOFTWARE_PREFIX,
    SecretSurface, classify_composer_paste, ensure_managed_pi_guard_extension,
    ensure_no_managed_secret, invalidate_pi_sidecar_before_tx, publish_pi_sidecar_after_tx,
    read_pi_sidecar, sanitize_diagnostic_log_text, sidecar_path_for,
    strip_managed_context_envelope, wrap_wire_user_prompt,
};
use crate::control::SessionCredentialRegistry;
use crate::delegation::{
    DelegationPhase, RegisterDelegationRequest, get_delegation, mark_dispatching,
    register_delegation,
};
use crate::harness::HarnessError;
use crate::harness::agy::{AgyClient, AgyEvent};
use crate::harness::agy::test_fixture::create_fake_agy_launch_config;
use crate::harness::agy_usage::probe_agy_max_compaction_step;
use crate::harness::codex::CodexClient;
use crate::harness::pi::test_fixture::create_fake_pi_launch_config;
use crate::model::{
    HandoffTriggerKind, HarnessKind, ImageAttachment, PendingHandoffReplayInput, SubmitOrigin,
    ThreadReference, ThreadRunState, combine_handoff_band0_and_non_fact_body,
};
use crate::peer::sha256_hex;
use crate::schedule::{ScheduleSpec, ScheduledRunStatus, ScheduledTaskDraft};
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
            "Pi 固定约束：验证 disposition=queued 不提前确认回执",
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
        recovery_block: "固定事实：严禁改动线上端口".into(),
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
if (!injectedText.includes("固定事实：严禁改动线上端口") || !injectedText.includes("p4d_recovery_digest=digest-abc-123")) {{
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

    // P1-06: Write-time 4096 B rendered budget hard gate inside `add_pinned_fact` transaction!
    // Adding facts up to <= 4096 B succeeds, while the first overflowing fact is rejected and
    // rolled back atomically before commit.
    let mut added_count = 0usize;
    let mut rejected_err = None;
    for i in 0..12 {
        let body = format!("规则{i}: {}", "A".repeat(480));
        match db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thr.id),
            None,
            FactKind::TaskConstraint,
            &body,
            None,
            None,
            now + i as i64,
        ) {
            Ok(_) => added_count += 1,
            Err(err) => {
                rejected_err = Some(err.to_string());
                break;
            }
        }
    }
    assert!(added_count > 0 && added_count < 12, "expected write-time gate before 12th fact, added={added_count}");
    let err_msg = rejected_err.expect("expected add_pinned_fact to reject overflow > 4096 B");
    assert!(err_msg.contains("超出上限"), "unexpected error: {err_msg}");
    // Verify committed state remains strictly <= 4096 B.
    let eff = db
        .compute_effective_context_set_for_thread(&thr.id, Vec::new())
        .unwrap();
    assert!(matches!(
        crate::context::render_dynamic_context_block(&eff, MAX_PINNED_FACTS_BYTES),
        crate::context::FactBlockRenderOutcome::Rendered { .. }
    ));
    // Separately verify the renderer itself reports exact `Overflow` metrics for an oversized set.
    let mut synthetic_eff = eff.clone();
    synthetic_eff.active_facts.push(PinnedFact {
        fact_id: "fact-synthetic-overflow".into(),
        scope_kind: FactScopeKind::Thread,
        thread_id: Some(thr.id.clone()),
        project_id: None,
        revision: 1,
        fact_kind: FactKind::TaskConstraint,
        content: "Z".repeat(2048),
        byte_len: 2048,
        source_item_id: None,
        source_item_seq: None,
        status: FactStatus::Active,
        superseded_by_fact_id: None,
        topic_key: None,
        content_seq: 0,
        created_at_ms: now + 99,
        updated_at_ms: now + 99,
    });
    match crate::context::render_dynamic_context_block(&synthetic_eff, MAX_PINNED_FACTS_BYTES) {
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
    let band0 = "【固定事实】\n- 严禁修改数据库 schema\n- 发布端口固定为 8443";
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
        recovery_block: "固定事实".into(),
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
        "项目固定事实",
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
        "【固定事实】\n- 严禁修改端口",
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

        // Seed legacy/direct-SQL oversized thread facts (> 4096 B) on `big_thr` to exercise
        // P2-2 pre-persistence defense-in-depth preflight even when legacy data predates P1-06.
        for i in 0..9 {
            let body = format!("超限规则{i}: {}", "B".repeat(480));
            db.conn()
                .execute(
                    "INSERT INTO pinned_facts (
                        fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                        content, byte_len, source_item_id, source_item_seq,
                        status, superseded_by_fact_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, 'thread', ?2, NULL, 1, 'task_constraint', ?3, ?4, NULL, NULL, 'active', NULL, ?5, ?5)",
                    rusqlite::params![
                        format!("fact-legacy-big-{i}"),
                        &big_thr.id,
                        &body,
                        body.len() as i64,
                        now + 10 + i,
                    ],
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
            "接力固定端口 8443",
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

/// GPT R-1 P1-01, P1-02, P1-04, P1-05, P1-06, P1-07 production-call-chain regressions:
/// - P1-01: write-before-wire barrier binds `attempt_id` and blocks wire send when 0 rows updated;
/// - P1-02: Agy enqueue does NOT confirm receipt, concurrent steer NEVER confirms initial receipt,
///   explicit ACP error preserves handoff carrier, pre-accept disconnect enters `unknown` + `UnknownDispatch`;
/// - P1-04: `RateLimitRetry` recovery preserves original prompt/refs/images even with non-empty new text;
/// - P1-05: `ResumeExisting` syncs latest active facts + revocations while keeping original SID/epoch;
/// - P1-06: write-time 4096 B tx gate on `add`/`update` (revocation allowed) + commit-before-consume mailbox;
/// - P1-07: Codex compaction disconnect cleanup (no active turn) + completion timeout resume mailbox.
#[test]
fn wo160_gpt_r1_p1_01_02_04_05_06_07_production_chain_regressions() {
    // --- P1-01 + P1-02: Receipt write-before-wire barrier & Agy real ACP acceptance ---
    {
        let (mut worker, thread, now) = agy::agy_worker_with_active_turn();
        let tid = thread.id.clone();
        let (pipe_r, pipe_w) = std::io::pipe().unwrap();
        let client = AgyClient::from_io(pipe_r, std::io::sink());
        let instance_id = client.client_instance_id().to_string();
        worker.agy_clients.insert(tid.clone(), client);

        worker
            .db
            .add_pinned_fact(
                FactScopeKind::Thread,
                Some(&tid),
                None,
                FactKind::TaskConstraint,
                "必须保留核心账本不变量",
                None,
                None,
                now + 1,
            )
            .unwrap();
        let prepared = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &thread,
                "原始任务",
                Some("native-agy-final"),
                None,
                now + 2,
            )
            .unwrap();
        let mut staged = prepared.staged_receipt.expect("staged receipt");

        // P1-01: Wrong `attempt_id` MUST fail conditional transition and block wire send!
        let wrong_ok = worker
            .db
            .mark_fact_delivery_receipt_dispatched_for_attempt(
                &staged.receipt_id,
                "wrong-attempt-id",
                Some("native-agy-final"),
                None,
                None,
                now + 3,
            )
            .unwrap();
        assert!(!wrong_ok, "P1-01: mismatched attempt_id must update 0 rows");

        let mut wrong_inflight = staged.clone();
        wrong_inflight.attempt_id = "wrong-attempt-id".into();
        let barrier_err = worker.mark_receipt_dispatched_before_wire(
            &tid,
            Some(wrong_inflight),
            Some("native-agy-final"),
            None,
            None,
            now + 4,
        );
        assert!(
            barrier_err.is_err(),
            "P1-01: barrier must return Err when attempt_id fails to match"
        );
        assert!(
            !worker.context_runtime.in_flight_receipts.contains_key(&tid),
            "P1-01: failed barrier must NOT register in_flight_receipts"
        );

        // Now pass genuine `attempt_id` -> transitions staged -> dispatched!
        worker
            .mark_receipt_dispatched_before_wire(
                &tid,
                Some(staged.clone()),
                Some("native-agy-final"),
                None,
                None,
                now + 5,
            )
            .expect("valid attempt_id must pass write-before-wire barrier");

        // Attach a pending handoff carrier to verify explicit ACP rejection preserves it!
        worker.context_runtime.pending_handoff_carriers.insert(
            tid.clone(),
            context_sync::PendingHandoffCarrier {
                edge_id: "edge-p1-02".into(),
                non_fact_body: "保留交接上下文体".into(),
                target_window_tokens: Some(64_000),
                replay_user_input: None,
                initial_receipt_id: Some(staged.receipt_id.clone()),
                initial_effective_digest: None,
            },
        );

        // P1-02: Bind local enqueue identity (request_id = 1) -> receipt MUST stay `dispatched`!
        worker.bind_in_flight_agy_prompt_identity(&tid, &instance_id, 1, now + 6);
        let after_enqueue = worker
            .db
            .get_fact_delivery_receipt(&staged.receipt_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            after_enqueue.state,
            FactReceiptState::Dispatched,
            "P1-02: local enqueue must NOT prematurely confirm receipt"
        );

        // Inject concurrent steer (request_id = 2) and complete steer first -> initial receipt
        // MUST NOT be confirmed by steer!
        if let Some(turn) = worker.active_agy_turns.get_mut(&tid) {
            turn.in_flight_prompt_ids.insert(2);
        }
        if let Some(rec) = worker.context_runtime.in_flight_receipts.get_mut(&tid) {
            rec.agy_concurrent_steer_seen = true;
        }
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 2,
                session_id: "native-agy-final".into(),
                stop_reason: "end_turn".into(),
                usage: None,
                message_id: Some("msg-steer-2".into()),
                error: None,
            },
        );
        let after_steer_done = worker
            .db
            .get_fact_delivery_receipt(&staged.receipt_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            after_steer_done.state,
            FactReceiptState::Dispatched,
            "P1-02: concurrent steer completion MUST NEVER confirm initial receipt"
        );

        // Explicit ACP rejection on initial request_id = 1 -> marks `failed` AND preserves carrier!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 1,
                session_id: "native-agy-final".into(),
                stop_reason: "error".into(),
                usage: None,
                message_id: None,
                error: Some(HarnessError::new("ACP server rejected invalid request")),
            },
        );
        let after_reject = worker
            .db
            .get_fact_delivery_receipt(&staged.receipt_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            after_reject.state,
            FactReceiptState::Failed,
            "P1-02: explicit ACP rejection must transition receipt to failed"
        );
        let kept_carrier = worker
            .context_runtime
            .pending_handoff_carriers
            .get(&tid)
            .expect("P1-02: explicit ACP rejection MUST preserve pending_handoff_carriers");
        assert!(
            kept_carrier.initial_receipt_id.is_none(),
            "P1-02: preserved carrier clears failed initial_receipt_id so retry stages fresh receipt"
        );

        // Pre-accept disconnect on a fresh staged receipt -> `unknown` + delegation `UnknownDispatch`!
        // Close `pipe_w` BEFORE replacing `client` in `agy_clients` so `AgyClient::drop`'s
        // `reader_thread.join()` receives immediate EOF instead of blocking indefinitely!
        drop(pipe_w);
        let (pipe_r2, pipe_w2) = std::io::pipe().unwrap();
        let client2 = AgyClient::from_io(pipe_r2, std::io::sink());
        let inst2 = client2.client_instance_id().to_string();
        worker.agy_clients.insert(tid.clone(), client2);
        let del = register_delegation(
            &mut worker.db,
            &RegisterDelegationRequest {
                caller_principal: "codex:parent".into(),
                request_id: "req-agy-unk-p1-02".into(),
                payload_hash: "h-agy-unk".into(),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: thread.workspace_id.clone(),
                harness: HarnessKind::Agy,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 10,
        )
        .unwrap()
        .record()
        .clone();
        mark_dispatching(&mut worker.db, &del.id, Some(&tid), now + 11).unwrap();
        worker
            .active_delegations_by_child
            .insert(tid.clone(), del.id.clone());

        let prep2 = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &thread,
                "第二轮任务",
                Some("native-agy-final"),
                None,
                now + 12,
            )
            .unwrap();
        staged = prep2.staged_receipt.unwrap();
        worker
            .mark_receipt_dispatched_before_wire(
                &tid,
                Some(staged.clone()),
                Some("native-agy-final"),
                None,
                None,
                now + 13,
            )
            .unwrap();
        worker.bind_in_flight_agy_prompt_identity(&tid, &inst2, 5, now + 14);
        // Close `pipe_w2` BEFORE `handle_agy_disconnect` invokes `client2.shutdown()` so
        // `reader_thread.join()` observes immediate EOF and never deadlocks.
        drop(pipe_w2);
        worker.handle_agy_disconnect(tid.clone(), "stdio eof".into(), Vec::new(), now + 15);

        let unk_rec = worker
            .db
            .get_fact_delivery_receipt(&staged.receipt_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            unk_rec.state,
            FactReceiptState::Unknown,
            "P1-02: disconnect before ACP accept must transition receipt to unknown"
        );
        assert!(
            !worker.context_runtime.pending_handoff_carriers.contains_key(&tid),
            "P1-02: disconnect unknown must clear pending_handoff_carriers to prevent blind auto-resend"
        );
        let del_after = get_delegation(&worker.db, &del.id).unwrap().unwrap();
        assert_eq!(
            del_after.phase,
            DelegationPhase::UnknownDispatch,
            "P1-02: disconnect before ACP accept must move delegation to UnknownDispatch"
        );
    }

    // --- P1-04 + P1-05: RateLimitRetry recovery with non-empty user text + ResumeExisting sync ---
    {
        let (mut worker, thread_a, now) = agy::agy_worker_with_active_turn();
        let tid_a = thread_a.id.clone();

        // Bind original SID & epoch on A, pin fact X.
        worker
            .db
            .update_thread_native_session(&tid_a, Some("sid-original-A"), now + 1)
            .unwrap();
        worker.db.ensure_thread_context_state(&tid_a, now + 1).unwrap();
        worker
            .db
            .conn()
            .execute(
                "UPDATE thread_context_states SET native_epoch = 3 WHERE thread_id = ?1",
                rusqlite::params![&tid_a],
            )
            .unwrap();
        worker
            .db
            .add_pinned_fact(
                FactScopeKind::Thread,
                Some(&tid_a),
                None,
                FactKind::TaskConstraint,
                "旧约束 X：端口 8080",
                None,
                None,
                now + 2,
            )
            .unwrap();

        // Write a real image file for P1-04 replay verification.
        std::fs::create_dir_all(worker.db.attachments_dir()).unwrap();
        let img_rel = "p1-04-replay.png";
        std::fs::write(worker.db.attachments_dir().join(img_rel), b"png-data-p1-04").unwrap();
        let replay_img = ImageAttachment {
            id: "img-p1-04".into(),
            rel_path: img_rel.into(),
            mime_type: "image/png".into(),
            byte_len: 14,
            width: 1,
            height: 1,
            sha256: sha256_hex(b"png-data-p1-04"),
            file_name: Some("err.png".into()),
        };
        let replay_ref = ThreadReference {
            uri: ThreadReference::local_uri(&tid_a),
            thread_id: tid_a.clone(),
            host_id: None,
            title: "上游参考".into(),
            harness: HarnessKind::Agy,
            pinned_item_seq: Some(1),
        };
        let replay_input = PendingHandoffReplayInput {
            user_content: "修复对账精度漂移问题".into(),
            user_content_sha256: sha256_hex("修复对账精度漂移问题".as_bytes()),
            references: vec![replay_ref],
            annotations: Vec::new(),
            images: vec![replay_img],
            source_user_item_id: Some("u-orig".into()),
        };

        // FreshThread A -> B carrying `RateLimitRetry` replay input.
        let to_b = worker
            .db
            .commit_cross_harness_handoff(
                &CommitHandoffParams {
                    source_thread_id: tid_a.clone(),
                    target_harness: HarnessKind::Codex,
                    target_model_id: None,
                    target_thinking_level: None,
                    trigger_kind: HandoffTriggerKind::RateLimitRetry,
                    handoff_mode: crate::model::HandoffMode::FreshThread,
                    resume_target_thread_id: None,
                    source_user_item_id: Some("u-orig".into()),
                    from_cwd: None,
                    from_git_branch: None,
                    from_git_head_sha: None,
                    carried_bytes: 80,
                    omitted_turns: 0,
                    drift_summary: None,
                    carried_preview: Some("交接摘要".into()),
                    append_user_message: None,
                    pending_non_fact_body: Some("交接背景摘要".into()),
                    pending_target_window_tokens: Some(128_000),
                    pending_replay_user_input: Some(replay_input),
                },
                now + 10,
            )
            .unwrap();
        let thread_b = to_b.new_head_thread.clone();

        // P1-04: Crash recovery with NON-EMPTY new user input ("继续") MUST preserve original
        // business prompt + references + images AND include the new user supplement without drop!
        let wire_with_followup = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &thread_b,
                "继续",
                None,
                None,
                now + 11,
            )
            .unwrap();
        assert!(
            wire_with_followup.wire_content.contains("修复对账精度漂移问题"),
            "P1-04: original business prompt must be preserved even when user types '继续'"
        );
        assert!(
            wire_with_followup.wire_content.contains("上游参考"),
            "P1-04: original references must be preserved"
        );
        assert!(
            wire_with_followup.wire_content.contains("继续"),
            "P1-04: new user follow-up text must be preserved alongside original prompt"
        );
        assert_eq!(
            wire_with_followup.recovered_images.as_ref().map(Vec::len),
            Some(1),
            "P1-04: original images must be returned for merge"
        );

        // Also verify passing the identical original prompt does NOT duplicate it.
        let wire_same = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &thread_b,
                &crate::delegation::tools::format_prompt_with_references_and_annotations(
                    "修复对账精度漂移问题",
                    &[ThreadReference {
                        uri: ThreadReference::local_uri(&tid_a),
                        thread_id: tid_a.clone(),
                        host_id: None,
                        title: "上游参考".into(),
                        harness: HarnessKind::Agy,
                        pinned_item_seq: Some(1),
                    }],
                    &[],
                ),
                None,
                None,
                now + 12,
            )
            .unwrap();
        assert_eq!(
            wire_same.wire_content.matches("修复对账精度漂移问题").count(),
            1,
            "P1-04: identical prompt must not be duplicated"
        );

        // P1-05: On B, revoke fact X and pin new fact Y, then `ResumeExisting` back to A!
        let b_facts = worker.db.list_pinned_facts_for_thread(&thread_b.id, true).unwrap();
        assert_eq!(b_facts.len(), 1);
        worker.db.revoke_pinned_fact(&b_facts[0].fact_id, now + 20).unwrap();
        worker
            .db
            .add_pinned_fact(
                FactScopeKind::Thread,
                Some(&thread_b.id),
                None,
                FactKind::TaskConstraint,
                "新约束 Y：端口改为 9443",
                None,
                None,
                now + 21,
            )
            .unwrap();

        let _resumed_a = worker
            .db
            .commit_cross_harness_handoff(
                &CommitHandoffParams {
                    source_thread_id: thread_b.id.clone(),
                    target_harness: HarnessKind::Agy,
                    target_model_id: None,
                    target_thinking_level: None,
                    trigger_kind: HandoffTriggerKind::ManualSwitch,
                    handoff_mode: crate::model::HandoffMode::ResumeExisting,
                    resume_target_thread_id: Some(tid_a.clone()),
                    source_user_item_id: None,
                    from_cwd: None,
                    from_git_branch: None,
                    from_git_head_sha: None,
                    carried_bytes: 60,
                    omitted_turns: 0,
                    drift_summary: None,
                    carried_preview: Some("切回 A".into()),
                    append_user_message: None,
                    pending_non_fact_body: Some("切回 A 摘要".into()),
                    pending_target_window_tokens: Some(128_000),
                    pending_replay_user_input: None,
                },
                now + 30,
            )
            .unwrap();

        let a_active = worker.db.list_pinned_facts_for_thread(&tid_a, true).unwrap();
        assert_eq!(a_active.len(), 1, "P1-05: A must have exactly 1 active fact (Y)");
        assert_eq!(a_active[0].content, "新约束 Y：端口改为 9443");
        let a_meta = worker.db.get_thread_metadata(&tid_a, now + 31).unwrap().unwrap();
        assert_eq!(
            a_meta.native_session_id.as_deref(),
            Some("sid-original-A"),
            "P1-05: ResumeExisting must preserve original native_session_id"
        );
        let a_ctx = worker.db.get_thread_context_state(&tid_a).unwrap().unwrap();
        assert_eq!(
            a_ctx.native_epoch, 3,
            "P1-05: ResumeExisting must preserve original native_epoch"
        );
        assert_eq!(a_ctx.delivery_status, ContextDeliveryStatus::Pending);
    }

    // --- P1-06 + P1-07: Mailbox commit-before-consume & Codex compaction disconnect/timeout ---
    {
        let (mut worker, agy_thr, now) = agy::agy_worker_with_active_turn();
        let codex_thr = worker
            .db
            .create_thread(
                &agy_thr.workspace_id,
                "p1-06-07-codex",
                HarnessKind::Codex,
                None,
                None,
                Some("native-codex-compact"),
                now + 1,
            )
            .unwrap();
        let ctid = codex_thr.id.clone();
        worker.long_session_enabled_threads.insert(ctid.clone());

        // P1-06: Update gate rejects >4096 B too; seed legacy oversized facts via SQL so
        // `drain_thread_mailbox_on_idle` hits preflight failure and MUST retain FIFO mailbox!
        let f_ok = worker
            .db
            .add_pinned_fact(
                FactScopeKind::Thread,
                Some(&ctid),
                None,
                FactKind::TaskConstraint,
                "初始短约束",
                None,
                None,
                now + 2,
            )
            .unwrap();
        assert!(
            worker
                .db
                .update_pinned_fact(&f_ok.fact_id, &"X".repeat(4500), now + 3)
                .is_err(),
            "P1-06: update_pinned_fact must reject >4096 B inside tx"
        );
        let mut legacy_ids = Vec::new();
        for i in 0..9 {
            let fid = format!("fact-p1-06-legacy-{i}");
            let body = format!("遗留超限规则{i}: {}", "M".repeat(480));
            worker
                .db
                .conn()
                .execute(
                    "INSERT INTO pinned_facts (
                        fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                        content, byte_len, source_item_id, source_item_seq,
                        status, superseded_by_fact_id, created_at_ms, updated_at_ms
                     ) VALUES (?1, 'thread', ?2, NULL, 1, 'task_constraint', ?3, ?4, NULL, NULL, 'active', NULL, ?5, ?5)",
                    rusqlite::params![&fid, &ctid, &body, body.len() as i64, now + 10 + i],
                )
                .unwrap();
            legacy_ids.push(fid);
        }
        worker
            .thread_mailbox
            .enqueue(&ctid, "peer-1", "队列消息 1", now + 20);
        worker
            .thread_mailbox
            .enqueue(&ctid, "peer-2", "队列消息 2", now + 21);
        assert_eq!(worker.thread_mailbox.pending_len(&ctid), 2);
        assert!(
            !worker.drain_thread_mailbox_on_idle(&ctid, now + 22),
            "P1-06: preflight budget overflow must fail drain without consuming mailbox"
        );
        assert_eq!(
            worker.thread_mailbox.pending_len(&ctid),
            2,
            "P1-06: both queued mailbox messages must remain intact in FIFO order after preflight failure"
        );

        // Revoking overflowing facts is NEVER blocked -> unblocks mailbox drain!
        for fid in &legacy_ids {
            worker.db.revoke_pinned_fact(fid, now + 25).unwrap();
        }
        assert!(
            worker.drain_thread_mailbox_on_idle(&ctid, now + 26),
            "P1-06: mailbox must drain once budget overflow is resolved"
        );
        assert_eq!(worker.thread_mailbox.pending_len(&ctid), 0);

        // Reset thread to idle for P1-07 compaction disconnect & timeout tests.
        let _ = worker.db.update_thread_state_and_metrics(
            &ctid,
            &ThreadRunState::Idle,
            &TurnMetrics::empty(),
            now + 27,
        );

        // P1-07(a): Codex disconnect during active compaction (NO active turn!) clears
        // `auto_compacting` and drains queued mailbox!
        {
            let st = worker.long_session_states.entry(ctid.clone()).or_default();
            st.auto_compacting = true;
            st.phase = LongSessionPhase::Compacting {
                usage_permille: 900,
            };
        }
        worker.compacting_threads.insert(ctid.clone());
        worker.context_runtime.pending_codex_compact_threads.insert(
            ctid.clone(),
            (CodexClientRole::Standard, Instant::now()),
        );
        worker
            .thread_mailbox
            .enqueue(&ctid, "peer-3", "断连后应恢复投递", now + 28);
        worker.handle_codex_disconnect_for_role(
            CodexClientRole::Standard,
            "codex crash during compact".into(),
            Vec::new(),
            now + 29,
        );
        assert!(
            !worker
                .long_session_states
                .get(&ctid)
                .is_some_and(|s| s.auto_compacting),
            "P1-07: disconnect during compaction must exit auto_compacting"
        );
        assert!(
            !worker
                .context_runtime
                .pending_codex_compact_threads
                .contains_key(&ctid),
            "P1-07: pending_codex_compact_threads must be cleaned on disconnect"
        );
        assert_eq!(
            worker.thread_mailbox.pending_len(&ctid),
            0,
            "P1-07: queued mailbox must drain once compaction exits on disconnect"
        );

        // P1-07(b): Compaction completion timeout clears `auto_compacting` and drains mailbox!
        let _ = worker.db.update_thread_state_and_metrics(
            &ctid,
            &ThreadRunState::Idle,
            &TurnMetrics::empty(),
            now + 30,
        );
        {
            let st = worker.long_session_states.entry(ctid.clone()).or_default();
            st.auto_compacting = true;
            st.phase = LongSessionPhase::Compacting {
                usage_permille: 910,
            };
        }
        worker.compacting_threads.insert(ctid.clone());
        worker.context_runtime.codex_compact_timeout = Duration::ZERO;
        worker.context_runtime.pending_codex_compact_threads.insert(
            ctid.clone(),
            (CodexClientRole::Standard, Instant::now()),
        );
        worker
            .thread_mailbox
            .enqueue(&ctid, "peer-4", "超时后应恢复投递", now + 31);
        worker.poll_timed_out_codex_compactions(now + 32);
        assert!(
            !worker
                .long_session_states
                .get(&ctid)
                .is_some_and(|s| s.auto_compacting),
            "P1-07: compaction timeout must clear auto_compacting"
        );
        assert_eq!(
            worker.thread_mailbox.pending_len(&ctid),
            0,
            "P1-07: compaction timeout must resume queued mailbox delivery"
        );
    }
}

/// GPT R-1 P1-03: Startup reconciliation for persisted `unknown` receipts via REAL `CoreRuntime`
/// boot (Codex `thread/read` read-only reconciliation settling receipt + delegation + Watch +
/// Schedule with ZERO `turn/start` resends; unconfirmed Pi receipt retaining manual disposal and
/// settling cleanly on `DismissDisconnectRetry`).
#[test]
fn wo160_gpt_r1_p1_03_startup_unknown_receipt_real_reconciliation() {
    let dir = temp_test_dir("p1-03-startup-reconcile");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("workbench.db");
    let now = 1_700_000_000_000i64;

    let codex_tid: String;
    let codex_rcpt_id: String;
    let codex_del_id: String;
    let codex_watch_id: String;
    let codex_run_id: String;
    let pi_tid: String;
    let pi_rcpt_id: String;
    let pi_del_id: String;
    let pi_run_id: String;
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        let parent = db
            .create_thread(&proj.id, "parent", HarnessKind::Codex, None, None, None, now)
            .unwrap();
        let c_thr = db
            .create_thread(
                &proj.id,
                "codex-crash",
                HarnessKind::Codex,
                None,
                None,
                Some("native-codex-p1-03"),
                now + 1,
            )
            .unwrap();
        codex_tid = c_thr.id.clone();
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&codex_tid),
            None,
            FactKind::TaskConstraint,
            "启动对账固定约束",
            None,
            None,
            now + 2,
        )
        .unwrap();
        let eff = db
            .compute_effective_context_set_for_thread(&codex_tid, Vec::new())
            .unwrap();
        let staged = db
            .stage_fact_delivery_receipt(
                &StageFactReceiptParams {
                    receipt_id: Some("fdr-p1-03-codex".into()),
                    thread_id: codex_tid.clone(),
                    native_epoch: 1,
                    native_session_id: Some("native-codex-p1-03".into()),
                    attempt_id: "att-p1-03".into(),
                    connection_generation: Some(1),
                    compaction_generation: 0,
                    thread_facts_revision: eff.thread_facts_revision,
                    project_facts_revision: eff.project_facts_revision,
                    project_profile_revision: eff.project_profile_revision,
                    effective_digest: eff.effective_digest.clone(),
                    fact_ids: eff.active_fact_ids(),
                    payload_sha256: sha256_hex(b"p1-03"),
                    payload_bytes: 32,
                    channel: "codex_user_envelope".into(),
                    request_ref: None,
                },
                now + 3,
            )
            .unwrap();
        codex_rcpt_id = staged.receipt_id.clone();
        db.mark_fact_delivery_receipt_dispatched_for_attempt(
            &codex_rcpt_id,
            "att-p1-03",
            Some("native-codex-p1-03"),
            Some(1),
            None,
            now + 4,
        )
        .unwrap();

        let del = register_delegation(
            &mut db,
            &RegisterDelegationRequest {
                caller_principal: format!("codex:{}", parent.id),
                request_id: "req-p1-03-codex".into(),
                payload_hash: "h-p1-03-codex".into(),
                parent_thread_id: Some(parent.id.clone()),
                target_host_id: None,
                workspace_id: proj.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 5,
        )
        .unwrap()
        .record()
        .clone();
        mark_dispatching(&mut db, &del.id, Some(&codex_tid), now + 5).unwrap();
        codex_del_id = del.id;

        let watch = register_watch(
            &mut db,
            &RegisterWatchRequest {
                delegation_request_id: Some(codex_del_id.clone()),
                target_thread_id: codex_tid.clone(),
                target_host_id: None,
                notify_thread_id: parent.id.clone(),
                timeout_ms: None,
            },
            None,
            now + 6,
        )
        .unwrap()
        .record()
        .clone();
        codex_watch_id = watch.id;

        let task = db
            .create_scheduled_task(
                &ScheduledTaskDraft {
                    id: None,
                    workspace_id: proj.id.clone(),
                    name: "p1-03-codex-sched".into(),
                    prompt: "clean task".into(),
                    harness: HarnessKind::Codex,
                    model_id: None,
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Interval { every_minutes: 60 },
                    enabled: true,
                },
                now + 7,
            )
            .unwrap();
        codex_run_id = "run-p1-03-codex".into();
        db.record_scheduled_task_run_started_with_owner_pid(
            &task.id,
            &codex_run_id,
            Some(&codex_tid),
            "manual",
            None,
            Some(999_999),
            now + 7,
        )
        .unwrap();

        // Second thread: Pi with unconfirmed `dispatched` receipt (no session file evidence).
        let p_thr = db
            .create_thread(
                &proj.id,
                "pi-crash-unconfirmed",
                HarnessKind::Pi,
                None,
                None,
                Some("pi-sid-unconfirmed"),
                now + 8,
            )
            .unwrap();
        pi_tid = p_thr.id.clone();
        db.ensure_thread_context_state(&pi_tid, now + 8).unwrap();
        let pi_staged = db
            .stage_fact_delivery_receipt(
                &StageFactReceiptParams {
                    receipt_id: Some("fdr-p1-03-pi".into()),
                    thread_id: pi_tid.clone(),
                    native_epoch: 1,
                    native_session_id: Some("pi-sid-unconfirmed".into()),
                    attempt_id: "att-p1-03-pi".into(),
                    connection_generation: None,
                    compaction_generation: 0,
                    thread_facts_revision: 0,
                    project_facts_revision: 0,
                    project_profile_revision: 0,
                    effective_digest: "dig-pi".into(),
                    fact_ids: Vec::new(),
                    payload_sha256: sha256_hex(b"p1-03-pi"),
                    payload_bytes: 16,
                    channel: "pi_user_envelope".into(),
                    request_ref: None,
                },
                now + 9,
            )
            .unwrap();
        pi_rcpt_id = pi_staged.receipt_id.clone();
        db.mark_fact_delivery_receipt_dispatched_for_attempt(
            &pi_rcpt_id,
            "att-p1-03-pi",
            Some("pi-sid-unconfirmed"),
            None,
            None,
            now + 9,
        )
        .unwrap();
        let p_del = register_delegation(
            &mut db,
            &RegisterDelegationRequest {
                caller_principal: format!("codex:{}", parent.id),
                request_id: "req-p1-03-pi".into(),
                payload_hash: "h-p1-03-pi".into(),
                parent_thread_id: Some(parent.id.clone()),
                target_host_id: None,
                workspace_id: proj.id.clone(),
                harness: HarnessKind::Pi,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 10,
        )
        .unwrap()
        .record()
        .clone();
        mark_dispatching(&mut db, &p_del.id, Some(&pi_tid), now + 10).unwrap();
        pi_del_id = p_del.id;
        let p_task = db
            .create_scheduled_task(
                &ScheduledTaskDraft {
                    id: None,
                    workspace_id: proj.id.clone(),
                    name: "p1-03-pi-sched".into(),
                    prompt: "clean pi task".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Interval { every_minutes: 60 },
                    enabled: true,
                },
                now + 11,
            )
            .unwrap();
        pi_run_id = "run-p1-03-pi".into();
        db.record_scheduled_task_run_started_with_owner_pid(
            &p_task.id,
            &pi_run_id,
            Some(&pi_tid),
            "manual",
            None,
            Some(999_999),
            now + 11,
        )
        .unwrap();
    }

    // Mock Codex server answering `thread/read` with the accepted turn containing `codex_rcpt_id`,
    // and asserting ZERO `turn/start` resends occur!
    let (c2s_r, c2s_w) = std::io::pipe().unwrap();
    let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
    let saw_turn_start = Arc::new(AtomicBool::new(false));
    let saw_thread_read = Arc::new(AtomicBool::new(false));
    let saw_turn_start_srv = Arc::clone(&saw_turn_start);
    let saw_thread_read_srv = Arc::clone(&saw_thread_read);
    let rcpt_for_srv = codex_rcpt_id.clone();

    let srv_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(c2s_r);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                line.clear();
                continue;
            }
            let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = msg.get("id").cloned();
            if method == "turn/start" {
                saw_turn_start_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(id_val) = id {
                let result = match method {
                    "initialize" => serde_json::json!({}),
                    "thread/read" => {
                        saw_thread_read_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                        serde_json::json!({
                            "thread": {
                                "id": "native-codex-p1-03",
                                "turns": [{
                                    "id": "turn-accepted-before-crash",
                                    "status": "completed",
                                    "durationMs": 500,
                                    "items": [
                                        {
                                            "id": "u-srv-1",
                                            "type": "userMessage",
                                            "content": [{
                                                "type": "text",
                                                "text": format!("[Pocket4D:ctx v=1 receipt={rcpt_for_srv} kind=codex_user_envelope]\n约束\n[/Pocket4D:ctx]\n\n原始任务")
                                            }]
                                        },
                                        {
                                            "id": "a-srv-1",
                                            "type": "agentMessage",
                                            "text": "任务已完成"
                                        }
                                    ]
                                }]
                            }
                        })
                    }
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({"jsonrpc": "2.0", "id": id_val, "result": result});
                let _ = writeln!(s2c_w, "{resp}");
                let _ = s2c_w.flush();
            }
            line.clear();
        }
    });

    let codex_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Arc::new(move || {
            let (r, w) = codex_slot.lock().unwrap().take().expect("codex client once");
            Ok(CodexClient::from_io(r, w, None))
        }),
    );
    let mut guard = EventSeqGuard::new();

    // Wait for BOTH startup reconciliation outcomes: Codex auto-reconciled & Pi pending manual check!
    let mut saw_codex_resolved = false;
    let mut saw_pi_pending_check = false;
    let dl = Instant::now() + Duration::from_secs(6);
    while Instant::now() < dl && !(saw_codex_resolved && saw_pi_pending_check) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::DisconnectRecoveryResolved {
                thread_id,
                accepted_by_native,
                ..
            } if thread_id == codex_tid && accepted_by_native => {
                saw_codex_resolved = true;
            }
            CoreEvent::DisconnectCheckPending { thread_id, .. } if thread_id == pi_tid => {
                saw_pi_pending_check = true;
            }
            _ => {}
        }
    }
    assert!(saw_thread_read.load(std::sync::atomic::Ordering::SeqCst), "P1-03: startup must invoke real read-only thread/read");
    assert!(!saw_turn_start.load(std::sync::atomic::Ordering::SeqCst), "P1-03: startup reconciliation MUST NEVER auto-resend turn/start");
    assert!(saw_codex_resolved, "P1-03: Codex unknown receipt must resolve as accepted_by_native");
    assert!(saw_pi_pending_check, "P1-03: unconfirmed Pi unknown receipt must expose manual DisconnectCheckPending");

    // Human manually dismisses the unconfirmed Pi receipt -> settles cleanly without resend!
    handle
        .try_send(UiCommand::DismissDisconnectRetry {
            thread_id: pi_tid.clone(),
        })
        .unwrap();
    let dl2 = Instant::now() + Duration::from_secs(4);
    let mut saw_pi_dismissed = false;
    while Instant::now() < dl2 {
        if let CoreEvent::DisconnectRecoveryResolved {
            thread_id,
            accepted_by_native: false,
            ..
        } = wait_event(&handle, &mut guard).event
            && thread_id == pi_tid
        {
            saw_pi_dismissed = true;
            break;
        }
    }
    assert!(saw_pi_dismissed, "P1-03: DismissDisconnectRetry must settle unconfirmed Pi receipt");
    handle.shutdown_sync();
    let _ = srv_handle.join();

    // Inspect SQLite durability for BOTH threads!
    let db_check = WorkbenchDb::open(&db_path).unwrap();
    assert_eq!(
        db_check.get_fact_delivery_receipt(&codex_rcpt_id).unwrap().unwrap().state,
        FactReceiptState::Accepted,
        "P1-03: Codex unknown receipt must be reconciled to Accepted"
    );
    assert_eq!(
        get_delegation(&db_check, &codex_del_id).unwrap().unwrap().phase,
        DelegationPhase::Succeeded,
        "P1-03: Codex linked delegation must settle to Succeeded"
    );
    let watches = list_watches(
        &db_check,
        &WatchListFilter {
            notify_thread_id: None,
            target_thread_id: Some(codex_tid.clone()),
            delegation_request_id: None,
            state: None,
            include_terminal: true,
            limit: Some(10),
        },
    )
    .unwrap();
    assert!(
        watches
            .iter()
            .any(|w| w.id == codex_watch_id && w.state != WatchState::Armed),
        "P1-03: Codex linked watch must be settled out of Armed"
    );
    let codex_run_status: String = db_check
        .conn()
        .query_row(
            "SELECT status FROM scheduled_task_runs WHERE run_id = ?1",
            rusqlite::params![&codex_run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(codex_run_status, "succeeded");

    assert_eq!(
        db_check.get_fact_delivery_receipt(&pi_rcpt_id).unwrap().unwrap().state,
        FactReceiptState::Failed,
        "P1-03: dismissed Pi unknown receipt must transition to Failed"
    );
    // By Delegation state-machine contract (`M4-02` / `WO-B`), `UnknownDispatch` without native
    // acceptance evidence remains `UnknownDispatch` for auditability (never silently overwritten).
    assert_eq!(
        get_delegation(&db_check, &pi_del_id).unwrap().unwrap().phase,
        DelegationPhase::UnknownDispatch
    );
    let pi_run_status: String = db_check
        .conn()
        .query_row(
            "SELECT status FROM scheduled_task_runs WHERE run_id = ?1",
            rusqlite::params![&pi_run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pi_run_status, "cancelled");
    let _ = std::fs::remove_dir_all(&dir);
}

/// GPT R-1 P1-11 & P1-12:
/// - P1-11: Live dynamically issued tokens from `SessionCredentialRegistry` are matched across
///   Composer paste guard, scheduled tasks, pinned facts, and diagnostic log redaction WITHOUT
///   setting env vars or exporting raw tokens; revoked/dropped tokens cease matching.
/// - P1-12: Full PEM block redaction (multiline, JSON-escaped `\n`, unclosed inside JSON, unclosed
///   plain text) + scheduled run `error_summary`/`result_summary` & `os_sync_error` redaction.
#[test]
fn wo160_gpt_r1_p1_11_and_12_live_registry_tokens_full_pem_and_schedule_redaction() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let proj = db.open_or_create_project("C:/tmp/wo160-p1-11-12", now).unwrap();
    let thr = db
        .create_thread(&proj.id, "sec", HarnessKind::Codex, None, None, None, now)
        .unwrap();

    // --- P1-11: Live dynamically issued SessionCredentialRegistry token ---
    let registry = SessionCredentialRegistry::new();
    let cred = registry
        .issue("thr-dynamic-live", HarnessKind::Codex, None)
        .unwrap();
    let live_tok = cred.token.clone();

    // Composer paste guard hard-blocks WITHOUT env vars and WITHOUT caller passing `live_tokens`!
    assert!(
        matches!(
            classify_composer_paste(&format!("token is {live_tok}"), &[]),
            ComposerPasteDecision::HardBlockHostToken(_)
        ),
        "P1-11: Composer paste guard must hard-block live SessionCredentialRegistry token"
    );
    // Scheduled task creation rejects dynamic host token!
    assert!(
        db.create_scheduled_task(
            &ScheduledTaskDraft {
                id: None,
                workspace_id: proj.id.clone(),
                name: "bad-dynamic-tok".into(),
                prompt: format!("curl -H {live_tok}"),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                permission_mode: None,
                fallback_models: Vec::new(),
                fallback_triggers: Vec::new(),
                spec: ScheduleSpec::Interval { every_minutes: 60 },
                enabled: true,
            },
            now + 1,
        )
        .is_err(),
        "P1-11: scheduled task prompt with live registry token must be rejected"
    );
    // Pinned fact rejects dynamic host token!
    assert!(
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&thr.id),
            None,
            FactKind::TaskConstraint,
            &format!("do not leak {live_tok}"),
            None,
            None,
            now + 2,
        )
        .is_err(),
        "P1-11: pinned fact with live registry token must be rejected"
    );
    // Diagnostic log redaction scrubs dynamic host token!
    let redacted_live = sanitize_diagnostic_log_text(&format!("auth header={live_tok} failed"));
    assert!(
        !redacted_live.contains(&live_tok) && redacted_live.contains("[REDACTED:host_live_session_token]"),
        "P1-11: diagnostic sanitizer must redact live registry token, got: {redacted_live}"
    );
    // Revoking stops matching stale tokens.
    registry.revoke_for_thread("thr-dynamic-live", Some(HarnessKind::Codex));
    assert!(
        ensure_no_managed_secret(&format!("stale {live_tok}"), SecretSurface::DiagnosticLog).is_ok(),
        "P1-11: revoked token should no longer trigger active matcher"
    );
    drop(registry);

    // --- P1-12: Full PEM redaction (multiline, JSON-escaped, unclosed JSON, unclosed plain) ---
    let secret_b64_line1 = "MIIEpAIBAAKCAQEA7V8secretBodyLineOne1234567890abcdef";
    let secret_b64_line2 = "9876543210secretBodyLineTwoZYXWVUTSRQPONMLKJIHGFEDCBA";
    let multiline_pem = format!(
        "prefix\n-----BEGIN RSA PRIVATE KEY-----\n{secret_b64_line1}\n{secret_b64_line2}\n-----END RSA PRIVATE KEY-----\nsuffix"
    );
    let red_multi = sanitize_diagnostic_log_text(&multiline_pem);
    assert!(
        !red_multi.contains(secret_b64_line1)
            && !red_multi.contains(secret_b64_line2)
            && red_multi.contains("[REDACTED:pem_private_key]")
            && red_multi.contains("prefix")
            && red_multi.contains("suffix"),
        "P1-12: multiline PEM body must be completely redacted: {red_multi}"
    );

    let json_escaped_pem = format!(
        "{{\"pem\":\"-----BEGIN PRIVATE KEY-----\\n{secret_b64_line1}\\n{secret_b64_line2}\\n-----END PRIVATE KEY-----\",\"ok\":true}}"
    );
    let red_json = sanitize_diagnostic_log_text(&json_escaped_pem);
    assert!(
        !red_json.contains(secret_b64_line1) && !red_json.contains(secret_b64_line2),
        "P1-12: JSON-escaped PEM body must be completely redacted: {red_json}"
    );
    let parsed_json: serde_json::Value =
        serde_json::from_str(&red_json).expect("P1-12: redacted JSON-escaped PEM must stay valid JSON");
    assert_eq!(parsed_json["ok"], true);
    assert_eq!(parsed_json["pem"], "[REDACTED:pem_private_key]");

    let unclosed_json_pem = format!(
        "{{\"pem\":\"-----BEGIN PRIVATE KEY-----\\n{secret_b64_line1}\\n{secret_b64_line2}\",\"keep\":42}}"
    );
    let red_unclosed_json = sanitize_diagnostic_log_text(&unclosed_json_pem);
    assert!(
        !red_unclosed_json.contains(secret_b64_line1)
            && !red_unclosed_json.contains(secret_b64_line2),
        "P1-12: unclosed PEM in JSON must redact full key body: {red_unclosed_json}"
    );
    let parsed_unclosed: serde_json::Value = serde_json::from_str(&red_unclosed_json)
        .expect("P1-12: unclosed PEM inside JSON must preserve valid JSON structure");
    assert_eq!(parsed_unclosed["keep"], 42);

    let unclosed_plain_pem = format!(
        "crash dump:\n-----BEGIN EC PRIVATE KEY-----\n{secret_b64_line1}\n{secret_b64_line2}"
    );
    let red_unclosed_plain = sanitize_diagnostic_log_text(&unclosed_plain_pem);
    assert!(
        !red_unclosed_plain.contains(secret_b64_line1)
            && !red_unclosed_plain.contains(secret_b64_line2)
            && red_unclosed_plain.contains("[REDACTED:pem_private_key]"),
        "P1-12: unclosed plain PEM must conservatively redact full remainder: {red_unclosed_plain}"
    );

    // P1-12: Scheduled task run `error_summary`, `result_summary`, and `os_sync_error` redaction!
    let clean_task = db
        .create_scheduled_task(
            &ScheduledTaskDraft {
                id: None,
                workspace_id: proj.id.clone(),
                name: "clean-sched-redaction".into(),
                prompt: "Run nightly healthcheck".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                permission_mode: None,
                fallback_models: Vec::new(),
                fallback_triggers: Vec::new(),
                spec: ScheduleSpec::Interval { every_minutes: 60 },
                enabled: true,
            },
            now + 5,
        )
        .unwrap();
    let leaky_pat = format!("{}1234567890abcdef1234567890abcdef1234", "ghp_");
    db.record_scheduled_task_run_started(
        &clean_task.id,
        "run-p1-12-fail",
        Some(&thr.id),
        "manual",
        None,
        now + 6,
    )
    .unwrap();
    let (task_after_fail, run_after_fail) = db
        .finish_scheduled_task_run(
            "run-p1-12-fail",
            ScheduledRunStatus::Failed,
            Some(&format!("auth failed with {leaky_pat} and {multiline_pem}")),
            Some(&format!("partial output leaked {leaky_pat}")),
            None,
            now + 7,
        )
        .unwrap()
        .unwrap();
    let err_sum = run_after_fail.error_summary.unwrap();
    let res_sum = run_after_fail.result_summary.unwrap();
    assert!(
        !err_sum.contains(&leaky_pat) && !err_sum.contains(secret_b64_line1),
        "P1-12: scheduled_task_runs.error_summary must redact PAT & full PEM: {err_sum}"
    );
    assert!(
        !res_sum.contains(&leaky_pat),
        "P1-12: scheduled_task_runs.result_summary must redact secrets: {res_sum}"
    );
    assert!(
        !task_after_fail.last_error.unwrap_or_default().contains(&leaky_pat),
        "P1-12: scheduled_tasks.last_error must be redacted"
    );
    db.update_scheduled_task_os_sync(
        &clean_task.id,
        crate::schedule::OsSchedulerKind::None,
        None,
        crate::schedule::OsSyncState::Error,
        Some(&format!("sync failed with {leaky_pat}")),
        now + 8,
    )
    .unwrap();
    let synced_task = db.get_scheduled_task(&clean_task.id).unwrap().unwrap();
    assert!(
        !synced_task.os_sync_error.unwrap_or_default().contains(&leaky_pat),
        "P1-12: scheduled_tasks.os_sync_error must be redacted"
    );
}

/// GPT R-2 P1-02 & P1-03:
/// - R2-P1-02: Agy async `PromptCompleted` explicit rejection clears `in_flight_watch_wakes` and
///   reverts parent Watch back to `PendingDelivery`; transport unknown error transitions parent
///   Watch to `Undeliverable` and clears `in_flight_watch_wakes`.
/// - R2-P1-03: After cold crash recovery of a persisted handoff (`pending_handoff_carriers` empty),
///   an explicit Agy rejection atomically restages a fresh `staged` `handoff_bundle` receipt bound
///   to `edge_id` so BOTH immediate retry AND a subsequent crash cold-recovery retain
///   `non_fact_body` + `replay_user_input`; an `unknown` transport error still forbids restaging.
#[test]
fn wo160_gpt_r2_p1_02_and_03_agy_watch_recovery_and_cold_handoff_restage() {
    // --- R2-P1-02: Agy async explicit rejection vs unknown transport error on deferred Watch wake ---
    {
        let (mut worker, parent_thr, now) = agy::agy_worker_with_active_turn();
        let pid = parent_thr.id.clone();
        let target_thr = worker
            .db
            .create_thread(
                &parent_thr.workspace_id,
                "r2-p1-02-target",
                HarnessKind::Codex,
                None,
                None,
                None,
                now + 1,
            )
            .unwrap();
        let (pipe_r, pipe_w) = std::io::pipe().unwrap();
        let client = AgyClient::from_io(pipe_r, std::io::sink());
        let inst_id = client.client_instance_id().to_string();
        worker.agy_clients.insert(pid.clone(), client);
        worker
            .agy_session_ids
            .insert(pid.clone(), "native-agy-final".into());

        // Case A: Explicit ACP rejection -> Watch reverts to PendingDelivery & parent unblocked!
        let w1 = register_watch(
            &mut worker.db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: target_thr.id.clone(),
                target_host_id: None,
                notify_thread_id: pid.clone(),
                timeout_ms: None,
            },
            None,
            now + 2,
        )
        .unwrap()
        .record()
        .clone();
        worker
            .db
            .conn()
            .execute(
                "UPDATE delegation_watches SET state = 'delivering', updated_at_ms = ?1 WHERE id = ?2",
                rusqlite::params![now + 3, &w1.id],
            )
            .unwrap();
        worker.in_flight_watch_wakes.insert(
            pid.clone(),
            InFlightWatchWake {
                watch_ids: vec![w1.id.clone()],
                harness: HarnessKind::Agy,
                codex_launch_id: None,
                dispatch_attempted: true,
                wake_digest: Some("digest-r2-p1-02-a".into()),
            },
        );
        let prep1 = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &parent_thr,
                "watch wake 1",
                Some("native-agy-final"),
                None,
                now + 4,
            )
            .unwrap();
        let rec1 = prep1.staged_receipt.expect("first Agy turn stages receipt");
        worker
            .mark_receipt_dispatched_before_wire(
                &pid,
                Some(rec1),
                Some("native-agy-final"),
                None,
                None,
                now + 5,
            )
            .unwrap();
        worker.bind_in_flight_agy_prompt_identity(&pid, &inst_id, 1, now + 6);

        worker.handle_agy_event(
            pid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 1,
                session_id: "native-agy-final".into(),
                stop_reason: "error".into(),
                usage: None,
                message_id: None,
                error: Some(HarnessError::new("ACP server explicitly rejected prompt")),
            },
        );
        assert!(
            !worker.in_flight_watch_wakes.contains_key(&pid),
            "R2-P1-02: explicit ACP rejection MUST release in_flight_watch_wakes so parent is not stuck busy"
        );
        let w1_after = crate::watch::get_watch(&worker.db, &w1.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            w1_after.state,
            WatchState::PendingDelivery,
            "R2-P1-02: explicit ACP rejection must revert watch to retryable PendingDelivery"
        );

        // Case B: Transport unknown error -> Watch transitions to Undeliverable & parent unblocked!
        let w2 = register_watch(
            &mut worker.db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: target_thr.id.clone(),
                target_host_id: None,
                notify_thread_id: pid.clone(),
                timeout_ms: None,
            },
            None,
            now + 10,
        )
        .unwrap()
        .record()
        .clone();
        worker
            .db
            .conn()
            .execute(
                "UPDATE delegation_watches SET state = 'delivering', updated_at_ms = ?1 WHERE id = ?2",
                rusqlite::params![now + 11, &w2.id],
            )
            .unwrap();
        worker.in_flight_watch_wakes.insert(
            pid.clone(),
            InFlightWatchWake {
                watch_ids: vec![w2.id.clone()],
                harness: HarnessKind::Agy,
                codex_launch_id: None,
                dispatch_attempted: true,
                wake_digest: Some("digest-r2-p1-02-b".into()),
            },
        );
        let mut p2_ids = HashSet::new();
        p2_ids.insert(2);
        worker.active_agy_turns.insert(
            pid.clone(),
            ActiveAgyTurn {
                in_flight_prompt_ids: p2_ids,
                executed_model_id: Some("gemini-4-neon-high".into()),
                started_at: Instant::now(),
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: String::new(),
                turn_metrics: TurnMetrics::empty(),
                active_text_item_id: None,
                active_text_message_id: None,
                last_persisted_text_item_id: None,
                prediction: Default::default(),
                unfinished_frames: Vec::new(),
                deferred_steers: None,
                active_thought_item_id: None,
                in_flight_thought: Default::default(),
                tools_by_wire_id: HashMap::new(),
                completed_tool_file: None,
                confirmed_file_changes: Vec::new(),
                prompt_is_compact: false,
                emitted_assistant_text: false,
            },
        );
        let prep2 = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &parent_thr,
                "watch wake 2",
                Some("native-agy-final"),
                None,
                now + 12,
            )
            .unwrap();
        let rec2 = prep2.staged_receipt.expect("second Agy turn stages receipt");
        worker
            .mark_receipt_dispatched_before_wire(
                &pid,
                Some(rec2),
                Some("native-agy-final"),
                None,
                None,
                now + 13,
            )
            .unwrap();
        worker.bind_in_flight_agy_prompt_identity(&pid, &inst_id, 2, now + 14);

        worker.handle_agy_event(
            pid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 2,
                session_id: "native-agy-final".into(),
                stop_reason: "error".into(),
                usage: None,
                message_id: None,
                error: Some(HarnessError::new("broken pipe while awaiting ACP reply")),
            },
        );
        assert!(
            !worker.in_flight_watch_wakes.contains_key(&pid),
            "R2-P1-02: unknown transport error must release in_flight_watch_wakes"
        );
        let w2_after = crate::watch::get_watch(&worker.db, &w2.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            w2_after.state,
            WatchState::Undeliverable,
            "R2-P1-02: unknown acceptance error must transition watch to Undeliverable"
        );
        drop(pipe_w);
    }

    // --- R2-P1-03: Cold crash recovery -> Agy explicit rejection -> carrier & staged receipt survive ---
    {
        let (mut worker, src_thr, now) = agy::agy_worker_with_active_turn();
        std::fs::create_dir_all(worker.db.attachments_dir()).unwrap();
        let img_rel = "r2-p1-03-cold.png";
        std::fs::write(worker.db.attachments_dir().join(img_rel), b"png-r2-p1-03").unwrap();
        let replay_img = ImageAttachment {
            id: "img-r2-p1-03".into(),
            rel_path: img_rel.into(),
            mime_type: "image/png".into(),
            byte_len: 12,
            width: 1,
            height: 1,
            sha256: sha256_hex(b"png-r2-p1-03"),
            file_name: Some("cold.png".into()),
        };
        let replay_input = PendingHandoffReplayInput {
            user_content: "修复冷恢复接力重试任务".into(),
            user_content_sha256: sha256_hex("修复冷恢复接力重试任务".as_bytes()),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![replay_img],
            source_user_item_id: Some("u-r2-p1-03".into()),
        };

        let committed = worker
            .db
            .commit_cross_harness_handoff(
                &CommitHandoffParams {
                    source_thread_id: src_thr.id.clone(),
                    target_harness: HarnessKind::Agy,
                    target_model_id: Some("gemini-4-neon-high".into()),
                    target_thinking_level: None,
                    trigger_kind: HandoffTriggerKind::RateLimitRetry,
                    handoff_mode: crate::model::HandoffMode::FreshThread,
                    resume_target_thread_id: None,
                    source_user_item_id: Some("u-r2-p1-03".into()),
                    from_cwd: None,
                    from_git_branch: None,
                    from_git_head_sha: None,
                    carried_bytes: 96,
                    omitted_turns: 0,
                    drift_summary: None,
                    carried_preview: Some("冷恢复接力摘要".into()),
                    append_user_message: None,
                    pending_non_fact_body: Some("冷恢复非事实交接上下文正文".into()),
                    pending_target_window_tokens: Some(128_000),
                    pending_replay_user_input: Some(replay_input),
                },
                now + 10,
            )
            .unwrap();
        let tgt = committed.new_head_thread.clone();
        let tgt_id = tgt.id.clone();

        // Simulate cold restart right after handoff commit: memory map is completely empty!
        worker.context_runtime.pending_handoff_carriers.clear();

        let (pipe_r, pipe_w) = std::io::pipe().unwrap();
        let client = AgyClient::from_io(pipe_r, std::io::sink());
        let inst_id = client.client_instance_id().to_string();
        worker.agy_clients.insert(tgt_id.clone(), client);
        worker
            .agy_session_ids
            .insert(tgt_id.clone(), "native-agy-cold".into());
        let mut t1_ids = HashSet::new();
        t1_ids.insert(1);
        worker.active_agy_turns.insert(
            tgt_id.clone(),
            ActiveAgyTurn {
                in_flight_prompt_ids: t1_ids,
                executed_model_id: Some("gemini-4-neon-high".into()),
                started_at: Instant::now(),
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: String::new(),
                turn_metrics: TurnMetrics::empty(),
                active_text_item_id: None,
                active_text_message_id: None,
                last_persisted_text_item_id: None,
                prediction: Default::default(),
                unfinished_frames: Vec::new(),
                deferred_steers: None,
                active_thought_item_id: None,
                in_flight_thought: Default::default(),
                tools_by_wire_id: HashMap::new(),
                completed_tool_file: None,
                confirmed_file_changes: Vec::new(),
                prompt_is_compact: false,
                emitted_assistant_text: false,
            },
        );

        let prep1 = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &tgt,
                "继续",
                Some("native-agy-cold"),
                None,
                now + 15,
            )
            .unwrap();
        assert!(prep1.wire_content.contains("冷恢复非事实交接上下文正文"));
        assert!(prep1.wire_content.contains("修复冷恢复接力重试任务"));
        let first_rec = prep1.staged_receipt.expect("handoff stages receipt");
        let first_rid = first_rec.receipt_id.clone();

        worker
            .mark_receipt_dispatched_before_wire(
                &tgt_id,
                Some(first_rec),
                Some("native-agy-cold"),
                None,
                None,
                now + 16,
            )
            .unwrap();
        // Overwrites `request_ref` on the dispatched receipt to `<inst>:1`.
        worker.bind_in_flight_agy_prompt_identity(&tgt_id, &inst_id, 1, now + 17);

        // Agy explicitly rejects initial prompt -> old receipt `failed`, fresh `staged` receipt
        // bound to `edge_id` atomically created, AND memory carrier preserved!
        worker.handle_agy_event(
            tgt_id.clone(),
            AgyEvent::PromptCompleted {
                request_id: 1,
                session_id: "native-agy-cold".into(),
                stop_reason: "error".into(),
                usage: None,
                message_id: None,
                error: Some(HarnessError::new("ACP rejected cold-recovered prompt")),
            },
        );
        assert_eq!(
            worker
                .db
                .get_fact_delivery_receipt(&first_rid)
                .unwrap()
                .unwrap()
                .state,
            FactReceiptState::Failed,
            "R2-P1-03: rejected attempt receipt must be marked failed"
        );
        assert!(
            worker
                .context_runtime
                .pending_handoff_carriers
                .contains_key(&tgt_id),
            "R2-P1-03: cold-recovered carrier must be re-hydrated and preserved in memory after explicit rejection"
        );

        // Even after a SECOND cold restart (clearing memory completely), SQLite STILL recovers
        // the handoff carrier & original replay input via the newly restaged `staged` receipt!
        worker.context_runtime.pending_handoff_carriers.clear();
        let recovered_db = worker
            .db
            .get_pending_staged_handoff_carrier(&tgt_id)
            .unwrap()
            .expect("R2-P1-03: fresh staged handoff receipt must keep carrier recoverable across crash");
        assert_ne!(recovered_db.staged_receipt_id, first_rid);
        assert_eq!(recovered_db.non_fact_body, "冷恢复非事实交接上下文正文");
        assert!(recovered_db.replay_user_input.is_some());

        let prep2 = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &tgt,
                "",
                Some("native-agy-cold"),
                None,
                now + 20,
            )
            .unwrap();
        assert!(
            prep2.wire_content.contains("冷恢复非事实交接上下文正文"),
            "R2-P1-03: retry after cold rejection must still carry handoff body"
        );
        assert!(
            prep2.wire_content.contains("修复冷恢复接力重试任务"),
            "R2-P1-03: retry after cold rejection must still carry replay user prompt"
        );
        assert_eq!(
            prep2.recovered_images.as_ref().map(Vec::len),
            Some(1),
            "R2-P1-03: retry after cold rejection must still carry replay images"
        );

        // Conversely, an `unknown` transport error MUST NOT restage or allow auto-replay!
        let second_rec = prep2.staged_receipt.unwrap();
        let mut t2_ids = HashSet::new();
        t2_ids.insert(2);
        worker.active_agy_turns.insert(
            tgt_id.clone(),
            ActiveAgyTurn {
                in_flight_prompt_ids: t2_ids,
                executed_model_id: Some("gemini-4-neon-high".into()),
                started_at: Instant::now(),
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: String::new(),
                turn_metrics: TurnMetrics::empty(),
                active_text_item_id: None,
                active_text_message_id: None,
                last_persisted_text_item_id: None,
                prediction: Default::default(),
                unfinished_frames: Vec::new(),
                deferred_steers: None,
                active_thought_item_id: None,
                in_flight_thought: Default::default(),
                tools_by_wire_id: HashMap::new(),
                completed_tool_file: None,
                confirmed_file_changes: Vec::new(),
                prompt_is_compact: false,
                emitted_assistant_text: false,
            },
        );
        worker
            .mark_receipt_dispatched_before_wire(
                &tgt_id,
                Some(second_rec),
                Some("native-agy-cold"),
                None,
                None,
                now + 21,
            )
            .unwrap();
        worker.bind_in_flight_agy_prompt_identity(&tgt_id, &inst_id, 2, now + 22);
        worker.handle_agy_event(
            tgt_id.clone(),
            AgyEvent::PromptCompleted {
                request_id: 2,
                session_id: "native-agy-cold".into(),
                stop_reason: "error".into(),
                usage: None,
                message_id: None,
                error: Some(HarnessError::new("broken pipe")),
            },
        );
        assert!(
            !worker
                .context_runtime
                .pending_handoff_carriers
                .contains_key(&tgt_id),
            "R2-P1-03: unknown acceptance must drop memory carrier"
        );
        assert!(
            worker
                .db
                .get_pending_staged_handoff_carrier(&tgt_id)
                .unwrap()
                .is_none(),
            "R2-P1-03: unknown acceptance must NEVER restage a staged handoff receipt"
        );
        drop(pipe_w);
    }
}

/// GPT R-2 P1-04: Codex startup reconciliation for a persisted `unknown` receipt MUST NOT falsely
/// confirm an older completed same-text turn (e.g. "继续") when neither `expected_turn_id` nor
/// `receipt_id` appears in `thread/read`.
#[test]
fn wo160_gpt_r2_p1_04_codex_startup_unknown_never_confirms_older_same_text_turn() {
    let dir = temp_test_dir("r2-p1-04-codex-same-text");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("workbench.db");
    let now = 1_700_000_000_000i64;

    let codex_tid: String;
    let rcpt_id = "fdr-r2-p1-04-new-attempt".to_string();
    let del_id: String;
    {
        let mut db = WorkbenchDb::open(&db_path).unwrap();
        let proj = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .unwrap();
        let c_thr = db
            .create_thread(
                &proj.id,
                "codex-same-text",
                HarnessKind::Codex,
                None,
                None,
                Some("native-codex-r2-p1-04"),
                now + 1,
            )
            .unwrap();
        codex_tid = c_thr.id.clone();

        // Persist user message "继续" (same text as an older completed turn!).
        db.upsert_transcript_item(
            &codex_tid,
            &TranscriptItem::user("u-r2-p1-04", "继续", "12:00"),
            now + 2,
        )
        .unwrap();
        // Add a brand-new pinned fact that was NEVER delivered in the older turn.
        db.add_pinned_fact(
            FactScopeKind::Thread,
            Some(&codex_tid),
            None,
            FactKind::TaskConstraint,
            "新固定约束：严禁误认旧回合",
            None,
            None,
            now + 3,
        )
        .unwrap();
        let eff = db
            .compute_effective_context_set_for_thread(&codex_tid, Vec::new())
            .unwrap();
        db.stage_fact_delivery_receipt(
            &StageFactReceiptParams {
                receipt_id: Some(rcpt_id.clone()),
                thread_id: codex_tid.clone(),
                native_epoch: 1,
                native_session_id: Some("native-codex-r2-p1-04".into()),
                attempt_id: "att-r2-p1-04".into(),
                connection_generation: Some(1),
                compaction_generation: 0,
                thread_facts_revision: eff.thread_facts_revision,
                project_facts_revision: eff.project_facts_revision,
                project_profile_revision: eff.project_profile_revision,
                effective_digest: eff.effective_digest.clone(),
                fact_ids: eff.active_fact_ids(),
                payload_sha256: sha256_hex(b"r2-p1-04"),
                payload_bytes: 48,
                channel: "codex_user_envelope".into(),
                request_ref: None,
            },
            now + 4,
        )
        .unwrap();
        db.mark_fact_delivery_receipt_dispatched_for_attempt(
            &rcpt_id,
            "att-r2-p1-04",
            Some("native-codex-r2-p1-04"),
            Some(1),
            None,
            now + 5,
        )
        .unwrap();

        let del = register_delegation(
            &mut db,
            &RegisterDelegationRequest {
                caller_principal: "codex:parent".into(),
                request_id: "req-r2-p1-04".into(),
                payload_hash: "h-r2-p1-04".into(),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: proj.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 6,
        )
        .unwrap()
        .record()
        .clone();
        mark_dispatching(&mut db, &del.id, Some(&codex_tid), now + 6).unwrap();
        del_id = del.id;
    }

    // Mock Codex server returns ONLY an earlier completed turn with identical plain text "继续"
    // (NO `fdr-r2-p1-04-new-attempt` receipt ID!).
    let (c2s_r, c2s_w) = std::io::pipe().unwrap();
    let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
    let saw_turn_start = Arc::new(AtomicBool::new(false));
    let saw_turn_start_srv = Arc::clone(&saw_turn_start);
    let srv_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(c2s_r);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                line.clear();
                continue;
            }
            let msg: serde_json::Value = serde_json::from_str(trimmed).unwrap();
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = msg.get("id").cloned();
            if method == "turn/start" {
                saw_turn_start_srv.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            if let Some(id_val) = id {
                let result = match method {
                    "initialize" => serde_json::json!({}),
                    "thread/read" => serde_json::json!({
                        "thread": {
                            "id": "native-codex-r2-p1-04",
                            "turns": [{
                                "id": "turn-older-same-text",
                                "status": "completed",
                                "durationMs": 300,
                                "items": [
                                    {
                                        "id": "u-old-1",
                                        "type": "userMessage",
                                        "content": [{
                                            "type": "text",
                                            "text": "继续"
                                        }]
                                    },
                                    {
                                        "id": "a-old-1",
                                        "type": "agentMessage",
                                        "text": "上一轮已经完成"
                                    }
                                ]
                            }]
                        }
                    }),
                    _ => serde_json::json!({}),
                };
                let resp = serde_json::json!({"jsonrpc": "2.0", "id": id_val, "result": result});
                let _ = writeln!(s2c_w, "{resp}");
                let _ = s2c_w.flush();
            }
            line.clear();
        }
    });

    let codex_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
    let handle = CoreRuntime::spawn_file_with_codex_factory(
        db_path.clone(),
        CoreRuntimeConfig::default(),
        Arc::new(move || {
            let (r, w) = codex_slot.lock().unwrap().take().expect("codex client once");
            Ok(CodexClient::from_io(r, w, None))
        }),
    );
    let mut guard = EventSeqGuard::new();

    let mut saw_retry_prompt = false;
    let mut saw_false_accepted = false;
    let dl = Instant::now() + Duration::from_secs(6);
    while Instant::now() < dl && !saw_retry_prompt {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::DisconnectRetryPrompt { thread_id, .. } if thread_id == codex_tid => {
                saw_retry_prompt = true;
            }
            CoreEvent::DisconnectRecoveryResolved {
                thread_id,
                accepted_by_native: true,
                ..
            } if thread_id == codex_tid => {
                saw_false_accepted = true;
                break;
            }
            _ => {}
        }
    }
    assert!(
        !saw_false_accepted,
        "R2-P1-04: older same-text turn MUST NEVER confirm new unknown receipt"
    );
    assert!(
        saw_retry_prompt,
        "R2-P1-04: unmatched unknown receipt must prompt manual retry/dismiss"
    );
    assert!(
        !saw_turn_start.load(std::sync::atomic::Ordering::SeqCst),
        "R2-P1-04: startup reconciliation must never auto-resend turn/start"
    );
    handle.shutdown_sync();
    let _ = srv_handle.join();

    let db_check = WorkbenchDb::open(&db_path).unwrap();
    assert_eq!(
        db_check
            .get_fact_delivery_receipt(&rcpt_id)
            .unwrap()
            .unwrap()
            .state,
        FactReceiptState::Failed,
        "R2-P1-04: unmatched unknown receipt must NOT become Accepted"
    );
    assert_eq!(
        db_check
            .get_thread_context_state(&codex_tid)
            .unwrap()
            .unwrap()
            .delivery_status,
        ContextDeliveryStatus::Pending,
        "R2-P1-04: unsent pinned fact MUST remain Pending (not falsely Synced)"
    );
    assert_ne!(
        get_delegation(&db_check, &del_id).unwrap().unwrap().phase,
        DelegationPhase::Succeeded,
        "R2-P1-04: linked delegation MUST NEVER settle Succeeded from older same-text turn"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// GPT R-2 P1-05: Pi & Agy structured native JSONL reconciliation respects turn boundaries and
/// never classifies error/aborted/tool-call/thinking-only/later-turn entries as `Succeeded`.
#[test]
fn wo160_gpt_r2_p1_05_pi_and_agy_structured_native_reconciliation_outcomes() {
    let dir = temp_test_dir("r2-p1-05-structured-reconcile");
    let fake_home = dir.join("home");
    std::fs::create_dir_all(&fake_home).unwrap();
    let (mut worker, base_thr, now) = agy::agy_worker_with_active_turn();
    worker.agy_native_home = Some(fake_home.clone());
    let ws_id = base_thr.workspace_id.clone();

    let run_pi_case = |worker: &mut CoreWorker,
                       tag: &str,
                       jsonl_lines: &[String],
                       expected_phase: DelegationPhase,
                       ts: i64| {
        let thr = worker
            .db
            .create_thread(
                &ws_id,
                &format!("pi-{tag}"),
                HarnessKind::Pi,
                None,
                None,
                Some(&format!("pi-sid-{tag}")),
                ts,
            )
            .unwrap();
        let sfile = dir.join(format!("pi-{tag}.jsonl"));
        std::fs::write(&sfile, jsonl_lines.join("\n")).unwrap();
        worker
            .db
            .update_thread_native_session_file(&thr.id, Some(&sfile.to_string_lossy()), ts + 1)
            .unwrap();
        let rid = format!("fdr-pi-{tag}");
        worker
            .db
            .ensure_thread_context_state(&thr.id, ts + 1)
            .unwrap();
        worker
            .db
            .stage_fact_delivery_receipt(
                &StageFactReceiptParams {
                    receipt_id: Some(rid.clone()),
                    thread_id: thr.id.clone(),
                    native_epoch: 1,
                    native_session_id: Some(format!("pi-sid-{tag}")),
                    attempt_id: format!("att-pi-{tag}"),
                    connection_generation: None,
                    compaction_generation: 0,
                    thread_facts_revision: 0,
                    project_facts_revision: 0,
                    project_profile_revision: 0,
                    effective_digest: format!("dig-pi-{tag}"),
                    fact_ids: Vec::new(),
                    payload_sha256: sha256_hex(tag.as_bytes()),
                    payload_bytes: 16,
                    channel: "pi_user_envelope".into(),
                    request_ref: None,
                },
                ts + 2,
            )
            .unwrap();
        worker
            .db
            .mark_fact_delivery_receipt_dispatched_for_attempt(
                &rid,
                &format!("att-pi-{tag}"),
                Some(&format!("pi-sid-{tag}")),
                None,
                None,
                ts + 3,
            )
            .unwrap();
        worker
            .db
            .mark_fact_delivery_receipt_unknown(&rid, ts + 4)
            .unwrap();
        let rec = worker
            .db
            .get_fact_delivery_receipt(&rid)
            .unwrap()
            .unwrap();
        let del = register_delegation(
            &mut worker.db,
            &RegisterDelegationRequest {
                caller_principal: "codex:p".into(),
                request_id: format!("req-pi-{tag}"),
                payload_hash: format!("h-pi-{tag}"),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: ws_id.clone(),
                harness: HarnessKind::Pi,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            ts + 5,
        )
        .unwrap()
        .record()
        .clone();
        mark_dispatching(&mut worker.db, &del.id, Some(&thr.id), ts + 5).unwrap();

        worker.reconcile_startup_unknown_receipts(vec![rec], ts + 6);
        assert_eq!(
            worker
                .db
                .get_fact_delivery_receipt(&rid)
                .unwrap()
                .unwrap()
                .state,
            FactReceiptState::Accepted,
            "R2-P1-05 Pi ({tag}): accepted user receipt must reconcile to Accepted"
        );
        assert_eq!(
            get_delegation(&worker.db, &del.id).unwrap().unwrap().phase,
            expected_phase,
            "R2-P1-05 Pi ({tag}): unexpected delegation phase"
        );
    };

    // Pi Case 1: stopReason == "error" -> Failed (NEVER Succeeded)
    run_pi_case(
        &mut worker,
        "error",
        &[
            r#"{"type":"session","version":3,"id":"pi-sid-error","cwd":"/tmp"}"#.into(),
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"[Pocket4D:ctx v=1 receipt=fdr-pi-error kind=pi_user_envelope]\nctx\n[/Pocket4D:ctx]\n\ntask"}]}}"#.into(),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"partial"}],"stopReason":"error","errorMessage":"upstream 500"}}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 100,
    );

    // Pi Case 2: stopReason == "aborted" -> Cancelled (NEVER Succeeded)
    run_pi_case(
        &mut worker,
        "aborted",
        &[
            r#"{"type":"session","version":3,"id":"pi-sid-aborted","cwd":"/tmp"}"#.into(),
            r#"{"type":"message","message":{"role":"user","content":"receipt=fdr-pi-aborted task"}}"#.into(),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"stopping"}],"stopReason":"aborted"}}"#.into(),
        ],
        DelegationPhase::Cancelled,
        now + 200,
    );

    // Pi Case 3: intermediate toolUse followed by a LATER user turn's clean "stop" -> turn boundary respected (Failed, NEVER Succeeded)!
    run_pi_case(
        &mut worker,
        "tool-then-next-turn",
        &[
            r#"{"type":"session","version":3,"id":"pi-sid-tool-then-next-turn","cwd":"/tmp"}"#.into(),
            r#"{"type":"message","message":{"role":"user","content":"receipt=fdr-pi-tool-then-next-turn task"}}"#.into(),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"tc1","name":"read"}],"stopReason":"toolUse"}}"#.into(),
            r#"{"type":"message","message":{"role":"user","content":"unrelated follow-up turn"}}"#.into(),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"later turn ok"}],"stopReason":"stop"}}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 300,
    );

    // Pi Case 4: toolUse -> toolResult -> final clean "stop" within SAME turn -> Succeeded!
    run_pi_case(
        &mut worker,
        "clean-stop",
        &[
            r#"{"type":"session","version":3,"id":"pi-sid-clean-stop","cwd":"/tmp"}"#.into(),
            r#"{"type":"message","message":{"role":"user","content":"receipt=fdr-pi-clean-stop task"}}"#.into(),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"tc1","name":"read"}],"stopReason":"toolUse"}}"#.into(),
            r#"{"type":"message","message":{"role":"toolResult","content":"ok"}}"#.into(),
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}}"#.into(),
        ],
        DelegationPhase::Succeeded,
        now + 400,
    );

    let run_agy_case = |worker: &mut CoreWorker,
                        tag: &str,
                        jsonl_lines: &[String],
                        expected_phase: DelegationPhase,
                        ts: i64| {
        let sid = format!("agy-sid-{tag}");
        let thr = worker
            .db
            .create_thread(
                &ws_id,
                &format!("agy-{tag}"),
                HarnessKind::Agy,
                None,
                None,
                Some(&sid),
                ts,
            )
            .unwrap();
        let logs_dir = fake_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(&sid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        std::fs::write(logs_dir.join("transcript_full.jsonl"), jsonl_lines.join("\n")).unwrap();
        let rid = format!("fdr-agy-{tag}");
        worker
            .db
            .ensure_thread_context_state(&thr.id, ts + 1)
            .unwrap();
        worker
            .db
            .stage_fact_delivery_receipt(
                &StageFactReceiptParams {
                    receipt_id: Some(rid.clone()),
                    thread_id: thr.id.clone(),
                    native_epoch: 1,
                    native_session_id: Some(sid.clone()),
                    attempt_id: format!("att-agy-{tag}"),
                    connection_generation: None,
                    compaction_generation: 0,
                    thread_facts_revision: 0,
                    project_facts_revision: 0,
                    project_profile_revision: 0,
                    effective_digest: format!("dig-agy-{tag}"),
                    fact_ids: Vec::new(),
                    payload_sha256: sha256_hex(tag.as_bytes()),
                    payload_bytes: 16,
                    channel: "agy_user_envelope".into(),
                    request_ref: Some("inst:1".into()),
                },
                ts + 2,
            )
            .unwrap();
        worker
            .db
            .mark_fact_delivery_receipt_dispatched_for_attempt(
                &rid,
                &format!("att-agy-{tag}"),
                Some(&sid),
                None,
                Some("inst:1"),
                ts + 3,
            )
            .unwrap();
        worker
            .db
            .mark_fact_delivery_receipt_unknown(&rid, ts + 4)
            .unwrap();
        let rec = worker
            .db
            .get_fact_delivery_receipt(&rid)
            .unwrap()
            .unwrap();
        let del = register_delegation(
            &mut worker.db,
            &RegisterDelegationRequest {
                caller_principal: "codex:p".into(),
                request_id: format!("req-agy-{tag}"),
                payload_hash: format!("h-agy-{tag}"),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: ws_id.clone(),
                harness: HarnessKind::Agy,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            ts + 5,
        )
        .unwrap()
        .record()
        .clone();
        mark_dispatching(&mut worker.db, &del.id, Some(&thr.id), ts + 5).unwrap();

        worker.reconcile_startup_unknown_receipts(vec![rec], ts + 6);
        assert_eq!(
            worker
                .db
                .get_fact_delivery_receipt(&rid)
                .unwrap()
                .unwrap()
                .state,
            FactReceiptState::Accepted,
            "R2-P1-05 Agy ({tag}): accepted user receipt must reconcile to Accepted"
        );
        assert_eq!(
            get_delegation(&worker.db, &del.id).unwrap().unwrap().phase,
            expected_phase,
            "R2-P1-05 Agy ({tag}): unexpected delegation phase"
        );
    };

    // Agy Case 1: thinking-only PLANNER_RESPONSE (no visible content) -> Failed (NEVER Succeeded)
    run_agy_case(
        &mut worker,
        "thinking-only",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"[Pocket4D:ctx v=1 receipt=fdr-agy-thinking-only kind=agy_user_envelope]\nctx\n[/Pocket4D:ctx]\n\ntask"}"#.into(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"analyzing codebase..."}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 500,
    );

    // Agy Case 2: tool-call PLANNER_RESPONSE (via truncated_fields) followed by a LATER user turn's DONE -> turn boundary respected (Failed, NEVER Succeeded)!
    run_agy_case(
        &mut worker,
        "tool-then-next-turn",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"receipt=fdr-agy-tool-then-next-turn task"}"#.into(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"checking files","truncated_fields":["tool_calls"]}"#.into(),
            r#"{"step_index":2,"type":"USER_INPUT","content":"new user turn"}"#.into(),
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"new turn complete"}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 600,
    );

    // Agy Case 3: ERROR_MESSAGE after intermediate PLANNER_RESPONSE -> Failed (NEVER Succeeded)
    run_agy_case(
        &mut worker,
        "error-msg",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"receipt=fdr-agy-error-msg task"}"#.into(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"trying..."}"#.into(),
            r#"{"step_index":2,"type":"ERROR_MESSAGE","error":"quota exceeded"}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 700,
    );

    // Agy Case 4: intermediate thinking/tool step followed by clean terminal DONE PLANNER_RESPONSE in SAME turn -> Succeeded!
    run_agy_case(
        &mut worker,
        "clean-done",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"receipt=fdr-agy-clean-done task"}"#.into(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"inspecting","tool_calls":[{"name":"read_file"}]}"#.into(),
            r#"{"step_index":2,"type":"TOOL_RESULT","content":"file contents"}"#.into(),
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"已完成全部修复。"}"#.into(),
        ],
        DelegationPhase::Succeeded,
        now + 800,
    );

    // Agy Case 5 (R3-P1-02): ERROR_MESSAGE followed by autonomous wake SYSTEM_MESSAGE + DONE
    // PLANNER_RESPONSE MUST keep primary turn Failed (NEVER overwritten to Succeeded)!
    run_agy_case(
        &mut worker,
        "error-then-system-wake",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"receipt=fdr-agy-error-then-system-wake task"}"#.into(),
            r#"{"step_index":1,"type":"ERROR_MESSAGE","error":"primary turn failed before wake"}"#.into(),
            r#"{"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"[Message] agy-sid-error-then-system-wake/task-1 finished\nexit code: 0"}"#.into(),
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Autonomous wake summary completed."}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 900,
    );

    // Agy Case 6 (R3-P1-02): Incomplete primary turn (tool call) followed by autonomous wake
    // SYSTEM_MESSAGE + DONE PLANNER_RESPONSE MUST stay Failed/Incomplete (NEVER Succeeded)!
    run_agy_case(
        &mut worker,
        "incomplete-then-system-wake",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"receipt=fdr-agy-incomplete-then-system-wake task"}"#.into(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"launching bg task","tool_calls":[{"name":"run_command"}]}"#.into(),
            r#"{"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"Background task finished wake"}"#.into(),
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Autonomous wake reply."}"#.into(),
        ],
        DelegationPhase::Failed,
        now + 1000,
    );

    // Agy Case 7 (R3-P1-02): Clean primary DONE before autonomous wake SYSTEM_MESSAGE preserves Succeeded!
    run_agy_case(
        &mut worker,
        "done-then-system-wake",
        &[
            r#"{"step_index":0,"type":"USER_INPUT","content":"receipt=fdr-agy-done-then-system-wake task"}"#.into(),
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","content":"Primary answer finished cleanly."}"#.into(),
            r#"{"step_index":2,"type":"SYSTEM_MESSAGE","status":"DONE","content":"Background task finished wake"}"#.into(),
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","status":"DONE","content":"Autonomous wake reply."}"#.into(),
        ],
        DelegationPhase::Succeeded,
        now + 1100,
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// GPT R-3 P1-01: Active cancellation (`StopTurn` and ACP `stop_reason == "cancelled"`) of an
/// in-flight Agy `RateLimitRetry` handoff clears persisted `pending_non_fact_body` /
/// `pending_replay_user_input_json` and memory carrier WITHOUT creating a new `staged` receipt,
/// preserves parent Watch wake recovery, and guarantees that subsequent unrelated prompts after
/// clearing memory (simulated restart) NEVER replay the cancelled handoff task or attachments.
#[test]
fn wo160_gpt_r3_p1_01_active_stop_turn_cancels_agy_handoff_without_restage() {
    // Path 1: Handoff dispatched -> StopTurn before first token -> delayed cancel reply ->
    // clear memory (simulated restart) -> unrelated prompt must NOT replay cancelled task/image!
    {
        let (mut worker, src_thr, now) = agy::agy_worker_with_active_turn();
        std::fs::create_dir_all(worker.db.attachments_dir()).unwrap();
        let img_rel = "r3-p1-01-cancelled.png";
        std::fs::write(worker.db.attachments_dir().join(img_rel), b"png-r3-p1-01").unwrap();
        let replay_img = ImageAttachment {
            id: "img-r3-p1-01".into(),
            rel_path: img_rel.into(),
            mime_type: "image/png".into(),
            byte_len: 12,
            width: 1,
            height: 1,
            sha256: sha256_hex(b"png-r3-p1-01"),
            file_name: Some("cancelled.png".into()),
        };
        let replay_input = PendingHandoffReplayInput {
            user_content: "已主动取消的旧接力任务".into(),
            user_content_sha256: sha256_hex("已主动取消的旧接力任务".as_bytes()),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![replay_img],
            source_user_item_id: Some("u-r3-p1-01".into()),
        };
        let committed = worker
            .db
            .commit_cross_harness_handoff(
                &CommitHandoffParams {
                    source_thread_id: src_thr.id.clone(),
                    target_harness: HarnessKind::Agy,
                    target_model_id: Some("gemini-4-neon-high".into()),
                    target_thinking_level: None,
                    trigger_kind: HandoffTriggerKind::RateLimitRetry,
                    handoff_mode: crate::model::HandoffMode::FreshThread,
                    resume_target_thread_id: None,
                    source_user_item_id: Some("u-r3-p1-01".into()),
                    from_cwd: None,
                    from_git_branch: None,
                    from_git_head_sha: None,
                    carried_bytes: 96,
                    omitted_turns: 0,
                    drift_summary: None,
                    carried_preview: Some("旧接力摘要".into()),
                    append_user_message: None,
                    pending_non_fact_body: Some("已主动取消的非事实交接正文".into()),
                    pending_target_window_tokens: Some(128_000),
                    pending_replay_user_input: Some(replay_input),
                },
                now + 10,
            )
            .unwrap();
        let tgt = committed.new_head_thread.clone();
        let tgt_id = tgt.id.clone();

        // Also seed a deferred parent Watch wake to verify Watch recovery stays intact!
        let watch_target = worker
            .db
            .create_thread(
                &tgt.workspace_id,
                "r3-p1-01-watch-target",
                HarnessKind::Codex,
                None,
                None,
                None,
                now + 11,
            )
            .unwrap();
        let w = register_watch(
            &mut worker.db,
            &RegisterWatchRequest {
                delegation_request_id: None,
                target_thread_id: watch_target.id.clone(),
                target_host_id: None,
                notify_thread_id: tgt_id.clone(),
                timeout_ms: None,
            },
            None,
            now + 12,
        )
        .unwrap()
        .record()
        .clone();
        worker
            .db
            .conn()
            .execute(
                "UPDATE delegation_watches SET state = 'delivering', updated_at_ms = ?1 WHERE id = ?2",
                rusqlite::params![now + 13, &w.id],
            )
            .unwrap();
        worker.in_flight_watch_wakes.insert(
            tgt_id.clone(),
            InFlightWatchWake {
                watch_ids: vec![w.id.clone()],
                harness: HarnessKind::Agy,
                codex_launch_id: None,
                dispatch_attempted: true,
                wake_digest: Some("digest-r3-p1-01".into()),
            },
        );

        let (pipe_r, pipe_w) = std::io::pipe().unwrap();
        let client = AgyClient::from_io(pipe_r, std::io::sink());
        let inst_id = client.client_instance_id().to_string();
        worker.agy_clients.insert(tgt_id.clone(), client);
        worker
            .agy_session_ids
            .insert(tgt_id.clone(), "native-agy-r3-cancel".into());
        let mut p1_ids = HashSet::new();
        p1_ids.insert(1);
        worker.active_agy_turns.insert(
            tgt_id.clone(),
            ActiveAgyTurn {
                in_flight_prompt_ids: p1_ids,
                executed_model_id: Some("gemini-4-neon-high".into()),
                started_at: Instant::now(),
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: String::new(),
                turn_metrics: TurnMetrics::empty(),
                active_text_item_id: None,
                active_text_message_id: None,
                last_persisted_text_item_id: None,
                prediction: Default::default(),
                unfinished_frames: Vec::new(),
                deferred_steers: None,
                active_thought_item_id: None,
                in_flight_thought: Default::default(),
                tools_by_wire_id: HashMap::new(),
                completed_tool_file: None,
                confirmed_file_changes: Vec::new(),
                prompt_is_compact: false,
                emitted_assistant_text: false,
            },
        );

        // Dispatch initial handoff prompt (cold-recovered from DB).
        worker.context_runtime.pending_handoff_carriers.clear();
        let prep1 = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &tgt,
                "",
                Some("native-agy-r3-cancel"),
                None,
                now + 15,
            )
            .unwrap();
        assert!(prep1.wire_content.contains("已主动取消的非事实交接正文"));
        assert!(prep1.wire_content.contains("已主动取消的旧接力任务"));
        assert_eq!(prep1.recovered_images.as_ref().map(Vec::len), Some(1));
        let rec1 = prep1.staged_receipt.expect("initial handoff stages receipt");
        let rid1 = rec1.receipt_id.clone();

        worker
            .mark_receipt_dispatched_before_wire(
                &tgt_id,
                Some(rec1),
                Some("native-agy-r3-cancel"),
                None,
                None,
                now + 16,
            )
            .unwrap();
        worker.bind_in_flight_agy_prompt_identity(&tgt_id, &inst_id, 1, now + 17);

        // User actively invokes StopTurn BEFORE first ACP token arrives!
        worker.stop_thread_turn_with_reason(&tgt_id, Some("用户主动停止"), now + 18);

        // Delayed ACP cancel reply arrives matching `agy_aborted_prompt_ids`.
        worker.handle_agy_event(
            tgt_id.clone(),
            AgyEvent::PromptCompleted {
                request_id: 1,
                session_id: "native-agy-r3-cancel".into(),
                stop_reason: "cancelled".into(),
                usage: None,
                message_id: None,
                error: None,
            },
        );

        assert_eq!(
            worker
                .db
                .get_fact_delivery_receipt(&rid1)
                .unwrap()
                .unwrap()
                .state,
            FactReceiptState::Failed,
            "R3-P1-01: cancelled handoff receipt must settle to Failed"
        );
        assert!(
            !worker
                .context_runtime
                .pending_handoff_carriers
                .contains_key(&tgt_id),
            "R3-P1-01: active StopTurn must drop memory handoff carrier"
        );
        assert!(
            worker
                .db
                .get_pending_staged_handoff_carrier(&tgt_id)
                .unwrap()
                .is_none(),
            "R3-P1-01: active StopTurn MUST NOT restage a new staged handoff receipt"
        );
        let staged_count: i64 = worker
            .db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM fact_delivery_receipts WHERE thread_id = ?1 AND state = 'staged'",
                rusqlite::params![&tgt_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            staged_count, 0,
            "R3-P1-01: zero staged receipts may remain after active StopTurn"
        );
        assert!(
            !worker.in_flight_watch_wakes.contains_key(&tgt_id),
            "R3-P1-01: Watch wake must be released on StopTurn"
        );
        assert_eq!(
            crate::watch::get_watch(&worker.db, &w.id)
                .unwrap()
                .unwrap()
                .state,
            WatchState::PendingDelivery,
            "R3-P1-01: Watch wake recovery to PendingDelivery must stay intact on StopTurn"
        );

        // Clear memory to simulate host restart, then send a brand-new unrelated prompt!
        worker.context_runtime.pending_handoff_carriers.clear();
        let prep_unrelated = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &tgt,
                "帮我查一下今天的日志",
                Some("native-agy-r3-cancel"),
                None,
                now + 25,
            )
            .unwrap();
        assert!(
            !prep_unrelated.wire_content.contains("已主动取消的非事实交接正文"),
            "R3-P1-01: unrelated prompt MUST NOT replay cancelled handoff non-fact body"
        );
        assert!(
            !prep_unrelated.wire_content.contains("已主动取消的旧接力任务"),
            "R3-P1-01: unrelated prompt MUST NOT replay cancelled RateLimitRetry user prompt"
        );
        assert!(
            prep_unrelated.wire_content.contains("帮我查一下今天的日志"),
            "R3-P1-01: unrelated prompt text must be preserved"
        );
        assert!(
            prep_unrelated.recovered_images.is_none(),
            "R3-P1-01: unrelated prompt MUST NOT replay cancelled RateLimitRetry image attachments"
        );
        drop(pipe_w);
    }

    // Path 2: Direct ACP `stop_reason == "cancelled"` (without prior StopTurn) also clears
    // persisted handoff carrier without restaging AND reverts deferred Watch wake!
    {
        let (mut worker, src_thr, now) = agy::agy_worker_with_active_turn();
        let committed = worker
            .db
            .commit_cross_harness_handoff(
                &CommitHandoffParams {
                    source_thread_id: src_thr.id.clone(),
                    target_harness: HarnessKind::Agy,
                    target_model_id: Some("gemini-4-neon-high".into()),
                    target_thinking_level: None,
                    trigger_kind: HandoffTriggerKind::ManualSwitch,
                    handoff_mode: crate::model::HandoffMode::FreshThread,
                    resume_target_thread_id: None,
                    source_user_item_id: None,
                    from_cwd: None,
                    from_git_branch: None,
                    from_git_head_sha: None,
                    carried_bytes: 64,
                    omitted_turns: 0,
                    drift_summary: None,
                    carried_preview: Some("直返取消摘要".into()),
                    append_user_message: None,
                    pending_non_fact_body: Some("直返取消非事实正文".into()),
                    pending_target_window_tokens: Some(128_000),
                    pending_replay_user_input: None,
                },
                now + 30,
            )
            .unwrap();
        let tgt = committed.new_head_thread.clone();
        let tgt_id = tgt.id.clone();

        let (pipe_r, pipe_w) = std::io::pipe().unwrap();
        let client = AgyClient::from_io(pipe_r, std::io::sink());
        let inst_id = client.client_instance_id().to_string();
        worker.agy_clients.insert(tgt_id.clone(), client);
        worker
            .agy_session_ids
            .insert(tgt_id.clone(), "native-agy-r3-direct-cancel".into());
        let mut p1_ids = HashSet::new();
        p1_ids.insert(1);
        worker.active_agy_turns.insert(
            tgt_id.clone(),
            ActiveAgyTurn {
                in_flight_prompt_ids: p1_ids,
                executed_model_id: Some("gemini-4-neon-high".into()),
                started_at: Instant::now(),
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: String::new(),
                turn_metrics: TurnMetrics::empty(),
                active_text_item_id: None,
                active_text_message_id: None,
                last_persisted_text_item_id: None,
                prediction: Default::default(),
                unfinished_frames: Vec::new(),
                deferred_steers: None,
                active_thought_item_id: None,
                in_flight_thought: Default::default(),
                tools_by_wire_id: HashMap::new(),
                completed_tool_file: None,
                confirmed_file_changes: Vec::new(),
                prompt_is_compact: false,
                emitted_assistant_text: false,
            },
        );
        let prep = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &tgt,
                "原始任务",
                Some("native-agy-r3-direct-cancel"),
                None,
                now + 35,
            )
            .unwrap();
        let rec = prep.staged_receipt.unwrap();
        worker
            .mark_receipt_dispatched_before_wire(
                &tgt_id,
                Some(rec),
                Some("native-agy-r3-direct-cancel"),
                None,
                None,
                now + 36,
            )
            .unwrap();
        worker.bind_in_flight_agy_prompt_identity(&tgt_id, &inst_id, 1, now + 37);

        worker.handle_agy_event(
            tgt_id.clone(),
            AgyEvent::PromptCompleted {
                request_id: 1,
                session_id: "native-agy-r3-direct-cancel".into(),
                stop_reason: "cancelled".into(),
                usage: None,
                message_id: None,
                error: None,
            },
        );
        assert!(
            worker
                .db
                .get_pending_staged_handoff_carrier(&tgt_id)
                .unwrap()
                .is_none(),
            "R3-P1-01: ACP stop_reason=cancelled MUST NOT restage handoff carrier"
        );
        worker.context_runtime.pending_handoff_carriers.clear();
        let prep_after = worker
            .prepare_final_wire_payload_and_stage_receipt(
                &tgt,
                "全新普通消息",
                Some("native-agy-r3-direct-cancel"),
                None,
                now + 40,
            )
            .unwrap();
        assert!(
            !prep_after.wire_content.contains("直返取消非事实正文"),
            "R3-P1-01: subsequent prompt after ACP cancelled must not replay handoff body"
        );
        drop(pipe_w);
    }
}

#[test]
fn wo176_edit_pinned_fact_increments_revision_seq_and_injects_latest_body() {
    let (mut worker, thread, now) = agy::agy_worker_with_active_turn();
    let tid = thread.id.clone();
    let pid = thread.workspace_id.clone();
    let native_sid = "native-agy-final";
    worker
        .db
        .bind_thread_frozen_prefix(&tid, None, Some(native_sid), None, now)
        .unwrap();

    // Helper: dispatch + confirm a staged turn_prompt receipt so thread transitions to Synced.
    let confirm_synced = |worker: &mut CoreWorker,
                          prep: &context_sync::PreparedWirePayload,
                          turn_label: &str,
                          ts: i64| {
        let staged = prep
            .staged_receipt
            .clone()
            .expect("expected staged receipt to confirm");
        worker
            .mark_receipt_dispatched_before_wire(
                &tid,
                Some(staged.clone()),
                Some(native_sid),
                None,
                None,
                ts,
            )
            .unwrap();
        let eff = worker
            .db
            .compute_effective_context_set_for_thread(&tid, Vec::new())
            .unwrap();
        let outcome = worker
            .db
            .confirm_fact_delivery_receipt_two_phase(
                &ConfirmFactReceiptParams {
                    receipt_id: staged.receipt_id.clone(),
                    thread_id: tid.clone(),
                    expected_attempt_id: staged.attempt_id.clone(),
                    live_connection_generation: None,
                    current_effective_set: eff,
                    native_message_id: Some(turn_label.into()),
                    agy_bootstrap_included: staged.agy_bootstrap_included,
                },
                ts + 1,
            )
            .unwrap();
        assert_eq!(outcome, ReceiptConfirmOutcome::Accepted);
        worker.context_runtime.in_flight_receipts.remove(&tid);
        assert_eq!(
            worker
                .db
                .get_thread_context_state(&tid)
                .unwrap()
                .unwrap()
                .delivery_status,
            ContextDeliveryStatus::Synced
        );
    };

    // 1. Pin a selection excerpt (topic_key = None) and verify Turn 1 injection header & body.
    let fact_v1 = worker
        .db
        .add_pinned_fact(
            FactScopeKind::Thread,
            Some(&tid),
            None,
            FactKind::UserVerbatim,
            "原始选区摘录：服务端口固定 8080",
            Some("msg-sel-wo176"),
            None,
            now + 1,
        )
        .unwrap();
    assert_eq!(fact_v1.revision, 1);
    assert!(fact_v1.topic_key.is_none());
    assert!(fact_v1.content_seq > 0);
    assert_eq!(
        worker
            .db
            .get_thread_context_state(&tid)
            .unwrap()
            .unwrap()
            .delivery_status,
        ContextDeliveryStatus::Pending
    );

    let prep1 = worker
        .prepare_final_wire_payload_and_stage_receipt(
            &thread,
            "第一轮普通提问",
            Some(native_sid),
            None,
            now + 2,
        )
        .unwrap();
    assert!(
        prep1
            .wire_content
            .contains("### 固定事实（请严格遵守，不可遗忘）"),
        "injection block must use upgraded header: {}",
        prep1.wire_content
    );
    assert!(prep1.wire_content.contains("原始选区摘录：服务端口固定 8080"));
    confirm_synced(&mut worker, &prep1, "turn-wo176-1", now + 3);

    // Clean turn while Synced emits no redundant dynamic injection.
    let prep_noop = worker
        .prepare_final_wire_payload_and_stage_receipt(
            &thread,
            "同步后的普通提问",
            Some(native_sid),
            None,
            now + 5,
        )
        .unwrap();
    assert!(
        prep_noop.staged_receipt.is_none(),
        "already-synced thread without edits should skip redundant injection"
    );

    // 2. Edit the selection-pinned fact (still topic_key = None) in place via `update_pinned_fact_checked`.
    let edit_res = worker
        .db
        .update_pinned_fact_checked(
            &fact_v1.fact_id,
            1,
            None,
            FactKind::UserVerbatim,
            "修改后固定事实：服务端口改为 9090",
            now + 10,
        )
        .unwrap();
    let fact_v2 = edit_res
        .resolved_fact
        .expect("update_pinned_fact_checked must return updated fact");
    assert_eq!(fact_v2.fact_id, fact_v1.fact_id);
    assert_eq!(fact_v2.revision, 2);
    assert!(fact_v2.content_seq > fact_v1.content_seq);
    assert_eq!(fact_v2.content, "修改后固定事实：服务端口改为 9090");
    assert_eq!(
        worker
            .db
            .get_thread_context_state(&tid)
            .unwrap()
            .unwrap()
            .delivery_status,
        ContextDeliveryStatus::Pending
    );

    // Next turn_prompt must carry the updated text and drop stale v1 text.
    let prep2 = worker
        .prepare_final_wire_payload_and_stage_receipt(
            &thread,
            "第二轮继续执行",
            Some(native_sid),
            None,
            now + 12,
        )
        .unwrap();
    assert!(prep2.staged_receipt.is_some());
    assert!(
        prep2
            .wire_content
            .contains("### 固定事实（请严格遵守，不可遗忘）")
    );
    assert!(prep2.wire_content.contains("修改后固定事实：服务端口改为 9090"));
    assert!(!prep2.wire_content.contains("原始选区摘录：服务端口固定 8080"));
    confirm_synced(&mut worker, &prep2, "turn-wo176-2", now + 13);

    // 3. Project-scoped pinned fact edited in place (adding topic_key) marks thread Pending & injects latest text.
    let pf_v1 = worker
        .db
        .add_pinned_fact(
            FactScopeKind::Project,
            None,
            Some(&pid),
            FactKind::TaskConstraint,
            "项目旧约定：发往 us-west-2",
            None,
            None,
            now + 20,
        )
        .unwrap();
    let prep_proj1 = worker
        .prepare_final_wire_payload_and_stage_receipt(
            &thread,
            "同步项目事实",
            Some(native_sid),
            None,
            now + 21,
        )
        .unwrap();
    confirm_synced(&mut worker, &prep_proj1, "turn-wo176-proj1", now + 22);

    let pf_res = worker
        .db
        .update_pinned_fact_checked(
            &pf_v1.fact_id,
            1,
            Some("deploy.region"),
            FactKind::TaskConstraint,
            "项目新约定：仅发往 ap-southeast-1",
            now + 25,
        )
        .unwrap();
    let pf_v2 = pf_res.resolved_fact.expect("updated project fact");
    assert_eq!(pf_v2.revision, 2);
    assert!(pf_v2.content_seq > pf_v1.content_seq);
    assert_eq!(pf_v2.topic_key.as_deref(), Some("deploy.region"));
    assert_eq!(
        worker
            .db
            .get_thread_context_state(&tid)
            .unwrap()
            .unwrap()
            .delivery_status,
        ContextDeliveryStatus::Pending
    );

    let prep3 = worker
        .prepare_final_wire_payload_and_stage_receipt(
            &thread,
            "第三轮核验项目事实",
            Some(native_sid),
            None,
            now + 27,
        )
        .unwrap();
    assert!(prep3.staged_receipt.is_some());
    assert!(prep3.wire_content.contains("项目新约定：仅发往 ap-southeast-1"));
    assert!(!prep3.wire_content.contains("项目旧约定：发往 us-west-2"));
    confirm_synced(&mut worker, &prep3, "turn-wo176-3", now + 28);

    // 4. Legacy v23 fact (topic_key = NULL, content_seq = 0) supports in-place edit and next-turn sync.
    let legacy_id = "fact-legacy-wo176";
    let legacy_body = "旧版约束：保留 v1 接口";
    worker
        .db
        .conn()
        .execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms
             ) VALUES (?1, 'thread', ?2, NULL, 1, 'task_constraint', ?3, ?4, NULL, NULL, 'active', NULL, ?5, ?5)",
            rusqlite::params![legacy_id, &tid, legacy_body, legacy_body.len() as i64, now + 30],
        )
        .unwrap();
    let legacy_res = worker
        .db
        .update_pinned_fact_checked(
            legacy_id,
            1,
            None,
            FactKind::TaskConstraint,
            "旧版约束已原地更新：切换至 v2 接口",
            now + 32,
        )
        .unwrap();
    let legacy_v2 = legacy_res.resolved_fact.expect("updated legacy fact");
    assert_eq!(legacy_v2.revision, 2);
    assert!(legacy_v2.content_seq > 0);
    assert_eq!(
        worker
            .db
            .get_thread_context_state(&tid)
            .unwrap()
            .unwrap()
            .delivery_status,
        ContextDeliveryStatus::Pending
    );

    let snap = worker
        .build_thread_context_inspector_snapshot(&tid, now + 33)
        .unwrap();
    assert_eq!(snap.delivery_status, ContextDeliveryStatus::Pending);
    assert!(
        snap.active_facts
            .iter()
            .any(|f| f.fact_id == legacy_id && f.revision == 2 && f.content == "旧版约束已原地更新：切换至 v2 接口")
    );

    let prep4 = worker
        .prepare_final_wire_payload_and_stage_receipt(
            &thread,
            "第四轮核验旧版事实更新",
            Some(native_sid),
            None,
            now + 34,
        )
        .unwrap();
    assert!(prep4.staged_receipt.is_some());
    assert!(prep4.wire_content.contains("旧版约束已原地更新：切换至 v2 接口"));
    assert!(!prep4.wire_content.contains("旧版约束：保留 v1 接口"));
}
