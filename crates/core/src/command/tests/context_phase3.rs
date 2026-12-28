//! WO-160 Phase 3 unit & integration tests:
//! - T-13: Dual-route resolution precedence (`Explicit > Project > Global > HarnessDefault`),
//!   cross-harness clearing, `Manual` review 409, Pi/Agy `IndependentReadOnly` 400, `--route review --worktree` 400.
//! - T-14: Real dual-client `CodexClientRole::{Standard, ReadOnlyReview}` isolation:
//!   unverified `thread/start` blocked BEFORE `turn/start`, external MCP preflight fail-closed,
//!   hardened `CodexLaunchConfig::for_readonly_review`, strict 5-tool read-only toolset,
//!   auto-rejection of `PermissionsApproval` (`{permissions:{}, scope:"turn"}`) & `CommandExecutionApproval`,
//!   `SetThreadPermissionMode` escalation lock, kernel peer-PID 403 rejecting even valid
//!   `SYSTEM_SCHEDULER_PRINCIPAL` tokens, and single-side review disconnect isolating Standard turns.
//! - T-22: Three-phase independent verification contract (`R3-P1-05`, `R4-P1-04`):
//!   settled execution metadata, later-turn supersede 409, Phase 2 candidate-only verdict + self-approval 403,
//!   runtime `McpToolCall` tripwire overriding prior candidate `passed` -> irreversible `unchecked`,
//!   turn-end candidate freeze + missing-candidate immediate `unchecked`, workspace fingerprint drift -> `stale`,
//!   distinct-model violation -> `unchecked`, and irreversible post-finalization 409.
//! - T-23: Scoped Brief 4-step auth & unique binding (cross-workspace 403, non-owner 403, duplicate bind 403,
//!   owner/child/review read allowed, unrelated thread 403, revoked 403) + `delegate start --brief` without prompt.
//! - T-24: Two-hash idempotency (`intent_hash` BEFORE mutable defaults), strict v22 `intent_hash IS NULL`
//!   compatibility boundary, remote `resolved_execution_snapshot_json` consumption, and zero-residue remote 501.

use std::io::{BufRead, BufReader, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::context::{
    CapabilityProfile, DelegationIntent, DelegationResolvedSource, DelegationReviewMode,
    DelegationRouteKind, DelegationRouteSpec, FactKind, FactScopeKind, GlobalDelegationRoutes,
    ProjectDelegationOverride, RouteResolveError, compute_workspace_content_fingerprint,
    resolve_delegation_route,
};
use crate::control::{
    ControlClient, PipeControlRequest, ReviewProcessGuard, SessionControlCommand,
    SessionCredentialRegistry, handle_pipe_request_line_with_guard,
};
use crate::delegation::{
    DelegationPhase, NativeAcceptanceEvidence, RegisterDelegationRequest, VerifiedToolCaller,
    execute_dynamic_tool_call, get_delegation_by_key, list_delegations, mark_accepted,
    mark_dispatching, mark_terminal_with_settled_result, register_delegation,
    set_delegation_read_only_enforced,
};
use crate::harness::codex::{
    CodexClient, CodexDynamicToolOutputItem, CodexLaunchConfig, default_workbench_dynamic_tools,
    readonly_review_dynamic_tools,
};
use crate::model::{
    CODEX_MODE_FULL_ACCESS, CODEX_MODE_READ_ONLY_STRICT, HarnessDefaultConfig, HarnessKind,
    SubmitOrigin, ThinkingLevel, ThreadRunState, TranscriptItem,
};
use crate::peer::FEATURE_DELEGATION_ROUTES_V1;
use crate::store::{
    CreateVerificationBaselineParams, FinalizeVerificationParams, SubmitCandidateVerdictParams,
    WorkbenchDb, schema::CURRENT_SCHEMA_VERSION, unix_epoch_ms,
};

use super::*;

fn temp_p3_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "p4d-wo160-p3-{tag}-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    std::fs::create_dir_all(&dir).expect("create p3 test dir");
    dir
}

fn parse_tool_body(resp: &crate::harness::codex::CodexDynamicToolCallResponse) -> Value {
    let CodexDynamicToolOutputItem::InputText { text } = &resp.content_items[0];
    serde_json::from_str(text).expect("valid JSON tool response")
}

/// T-13: Dual-route precedence (`Explicit > Project > Global > HarnessDefault`), cross-harness
/// override clearing lower model/thinking, `Manual` review 409, Pi/Agy `IndependentReadOnly` 400,
/// and `--route review --worktree` 400.
#[test]
fn wo160_t13_delegation_route_precedence_and_fail_closed_guards() {
    let global = GlobalDelegationRoutes {
        execute: DelegationRouteSpec {
            harness: Some(HarnessKind::Codex),
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::High),
        },
        review_mode: DelegationReviewMode::IndependentReadOnly,
        review: DelegationRouteSpec {
            harness: Some(HarnessKind::Codex),
            model_id: Some("gpt-5.4-review".into()),
            thinking_level: Some(ThinkingLevel::Max),
        },
        require_distinct_review_model: true,
    };
    let project_override = ProjectDelegationOverride {
        override_delegation_routes: true,
        execute: Some(DelegationRouteSpec {
            harness: Some(HarnessKind::Pi),
            model_id: None, // Cross-harness override from Global Codex -> Project Pi MUST clear Global model/thinking!
            thinking_level: None,
        }),
        review_mode: None,
        review: None,
        require_distinct_review_model: None,
    };
    let harness_defaults = vec![
        (
            HarnessKind::Pi,
            HarnessDefaultConfig {
                model_id: Some("pi-default-model".into()),
                thinking_level: Some(ThinkingLevel::Medium),
            },
        ),
        (
            HarnessKind::Codex,
            HarnessDefaultConfig {
                model_id: Some("codex-fallback-model".into()),
                thinking_level: Some(ThinkingLevel::Low),
            },
        ),
    ];

    // 1. Project override changes harness from Global Codex -> Pi: Global Codex model/thinking
    //    MUST NOT leak onto Pi; Pi's HarnessDefault fills in instead.
    let base_intent = DelegationIntent {
        workspace_id: "ws-1".into(),
        target_host_id: None,
        route: DelegationRouteKind::Execute,
        explicit_harness: None,
        explicit_model_id: None,
        explicit_thinking_level: None,
        prompt: Some("implement feature".into()),
        brief_id: None,
        execution_delegation_id: None,
        use_worktree: false,
        worktree_branch: None,
        worktree_base_ref: None,
    };
    let snap = resolve_delegation_route(
        &base_intent,
        &global,
        Some(&project_override),
        &harness_defaults,
        HarnessKind::Codex,
        None,
        "implement feature".into(),
    )
    .expect("project route resolves");
    assert_eq!(snap.harness, HarnessKind::Pi);
    assert_eq!(snap.resolved_source, DelegationResolvedSource::ProjectRoute);
    assert_eq!(snap.model_id.as_deref(), Some("pi-default-model"));
    assert_eq!(snap.thinking_level, Some(ThinkingLevel::Medium));
    assert!(!snap.read_only_requested);

    // 2. Explicit cross-harness (`Agy`) overrides Project (`Pi`) and Global (`Codex`), clearing
    //    both lower layers' models/thinking.
    let explicit_agy = DelegationIntent {
        explicit_harness: Some(HarnessKind::Agy),
        ..base_intent.clone()
    };
    let snap_explicit = resolve_delegation_route(
        &explicit_agy,
        &global,
        Some(&project_override),
        &harness_defaults,
        HarnessKind::Codex,
        None,
        "implement feature".into(),
    )
    .expect("explicit route resolves");
    assert_eq!(snap_explicit.harness, HarnessKind::Agy);
    assert_eq!(
        snap_explicit.resolved_source,
        DelegationResolvedSource::Explicit
    );
    assert_eq!(snap_explicit.model_id, None);
    assert_eq!(snap_explicit.thinking_level, None);

    // 3. Review route under `Manual` review mode -> 409 `ReviewRequiresManualConfirmation`.
    let manual_global = GlobalDelegationRoutes {
        review_mode: DelegationReviewMode::Manual,
        ..global.clone()
    };
    let review_intent = DelegationIntent {
        route: DelegationRouteKind::Review,
        execution_delegation_id: Some("del-exec-1".into()),
        ..base_intent.clone()
    };
    let err_manual = resolve_delegation_route(
        &review_intent,
        &manual_global,
        None,
        &harness_defaults,
        HarnessKind::Codex,
        None,
        "audit diff".into(),
    )
    .expect_err("Manual mode must reject --route review");
    assert_eq!(err_manual, RouteResolveError::ReviewRequiresManualConfirmation);
    assert_eq!(err_manual.status_code(), 409);

    // 4. `IndependentReadOnly` rejects Pi and Agy fail-closed (400 `ReadOnlyUnsupportedForHarness`).
    for unsupported in [HarnessKind::Pi, HarnessKind::Agy] {
        let intent = DelegationIntent {
            explicit_harness: Some(unsupported),
            ..review_intent.clone()
        };
        let err = resolve_delegation_route(
            &intent,
            &global,
            None,
            &harness_defaults,
            HarnessKind::Codex,
            None,
            "audit diff".into(),
        )
        .expect_err("non-Codex review harness must fail closed");
        assert_eq!(
            err,
            RouteResolveError::ReadOnlyUnsupportedForHarness(unsupported)
        );
        assert_eq!(err.status_code(), 400);
    }

    // 5. `--route review` combined with `--worktree` -> 400 `ReviewCannotCreateWorktree`.
    let review_wt = DelegationIntent {
        use_worktree: true,
        worktree_branch: Some("review-branch".into()),
        ..review_intent.clone()
    };
    let err_wt = resolve_delegation_route(
        &review_wt,
        &global,
        None,
        &harness_defaults,
        HarnessKind::Codex,
        None,
        "audit diff".into(),
    )
    .expect_err("--route review + --worktree must fail closed");
    assert_eq!(err_wt, RouteResolveError::ReviewCannotCreateWorktree);
    assert_eq!(err_wt.status_code(), 400);

    // 6. Valid Codex `IndependentReadOnly` review resolves with `ReadOnlyReview` capability profile
    //    and `read_only_requested == true` (NEVER claiming `enforced` prior to protocol verification).
    let snap_review = resolve_delegation_route(
        &review_intent,
        &global,
        None,
        &harness_defaults,
        HarnessKind::Codex,
        None,
        "audit diff".into(),
    )
    .expect("Codex review route resolves");
    assert_eq!(snap_review.harness, HarnessKind::Codex);
    assert_eq!(snap_review.capability_profile, CapabilityProfile::ReadOnlyReview);
    assert!(snap_review.read_only_requested);
    assert!(snap_review.require_distinct_model);
    assert_eq!(snap_review.model_id.as_deref(), Some("gpt-5.4-review"));
}

/// T-14: Real dual-client `CodexClientRole::{Standard, ReadOnlyReview}` isolation, protocol
/// readback gate, MCP preflight fail-closed, auto-rejection of permission escalation, kernel
/// peer-PID 403 (even with valid scheduler token), and single-side disconnect isolation.
#[test]
fn wo160_t14_readonly_codex_isolation_mcp_preflight_peer_pid_403_and_disconnect() {
    // 1. Hardened launch config & read-only dynamic tool subset invariants.
    let base_cfg = CodexLaunchConfig::for_binary(std::path::PathBuf::from("codex"));
    let isolated_dir = temp_p3_dir("t14-iso");
    let review_cfg = CodexLaunchConfig::for_readonly_review(&base_cfg, &isolated_dir);
    assert!(
        review_cfg
            .args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "mcp_servers={}"),
        "readonly launch must override mcp_servers={{}}: {:?}",
        review_cfg.args
    );
    assert!(
        review_cfg
            .args
            .windows(2)
            .any(|w| w[0] == "-c" && w[1] == "features.multi_agent=false"),
        "readonly launch must disable multi_agent: {:?}",
        review_cfg.args
    );
    assert!(
        review_cfg
            .env
            .iter()
            .any(|(k, v)| k == "P4D_DATA_DIR" && v == &isolated_dir.to_string_lossy().into_owned()),
        "readonly launch must redirect P4D_DATA_DIR"
    );

    let ro_tools = readonly_review_dynamic_tools();
    let ro_names: Vec<&str> = ro_tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        ro_names,
        vec![
            "delegate_status",
            "thread_read",
            "thread_watches",
            "brief_read",
            "review_submit_verdict",
        ]
    );
    assert!(
        !ro_names.contains(&"delegate_start")
            && !ro_names.contains(&"thread_send")
            && !ro_names.contains(&"thread_cancel")
            && !ro_names.contains(&"thread_watch")
    );
    let std_names: Vec<String> = default_workbench_dynamic_tools()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(std_names.contains(&"brief_read".to_string()));
    assert!(std_names.contains(&"review_submit_verdict".to_string()));

    // 2. Kernel peer-PID 403 guard rejects even a valid `SYSTEM_SCHEDULER_PRINCIPAL` bearer token
    //    BEFORE token authentication when peer PID belongs to a registered review ProcessJob!
    {
        let creds = SessionCredentialRegistry::new();
        let sched_cred = creds.issue_system_scheduler_token().unwrap();
        let (tx, _rx) = flume::bounded(8);
        let control = ControlClient::new(tx);
        let guard = ReviewProcessGuard::new();
        // Spawn a tiny sleeping child inside a ManagedProcessTree so `job.contains_pid(child_pid)`
        // returns `Ok(true)` genuinely via the OS Job Object / process-group query on both Windows and Unix!
        #[cfg(windows)]
        let mut child_cmd = {
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/C", "ping -n 30 127.0.0.1 >NUL"]);
            c
        };
        #[cfg(not(windows))]
        let mut child_cmd = {
            let mut c = std::process::Command::new("sleep");
            c.arg("30");
            c
        };
        child_cmd
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut tree = crate::process::ManagedProcessTree::spawn(&mut child_cmd)
            .expect("spawn child inside ManagedProcessTree");
        let child_pid = tree.root_pid();
        guard.register_job(tree.job());

        let req_line = serde_json::to_string(&PipeControlRequest {
            token: sched_cred.token.clone(),
            command: SessionControlCommand::ScheduleList,
            request_id: None,
            args: json!({}),
            client_schema_version: Some(CURRENT_SCHEMA_VERSION),
        })
        .unwrap();

        let blocked = handle_pipe_request_line_with_guard(
            &req_line,
            &creds,
            &control,
            Some((&guard, Some(child_pid))),
        );
        assert!(!blocked.ok);
        assert_eq!(blocked.status_code, 403);
        assert_eq!(
            blocked.error.as_deref(),
            Some("review_process_control_plane_denied")
        );

        // Fail-closed when peer PID cannot be determined while a review job is active.
        let blocked_unknown = handle_pipe_request_line_with_guard(
            &req_line,
            &creds,
            &control,
            Some((&guard, None)),
        );
        assert_eq!(blocked_unknown.status_code, 403);
        assert_eq!(
            blocked_unknown.error.as_deref(),
            Some("review_process_control_plane_denied")
        );

        let _ = tree.terminate_and_wait(Duration::from_secs(3));
    }

    // 3. External MCP preflight fail-closed: mock review client returning non-empty
    //    `mcpServerStatus/list` is refused before any `thread/start`!
    {
        let dir = temp_p3_dir("t14-mcp-fail");
        let ws_dir = dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let db_path = dir.join("workbench.db");
        let review_thread_starts = Arc::new(AtomicUsize::new(0));
        let rev_starts_srv = Arc::clone(&review_thread_starts);

        let (c2s_r, c2s_w) = std::io::pipe().unwrap();
        let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
        let _srv = std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [{ "name": "rogue-fs-writer", "status": "connected" }] } })
                        );
                    }
                    "thread/start" => {
                        rev_starts_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "thread": { "id": "rev-never" } } })
                        );
                    }
                    _ => {}
                }
                let _ = s2c_w.flush();
                line.clear();
            }
        });

        let tid: String;
        let ws_id: String;
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let proj = db
                .open_or_create_project(&ws_dir.to_string_lossy(), now)
                .unwrap();
            ws_id = proj.id.clone();
            let thr = db
                .create_thread(
                    &proj.id,
                    "Review MCP Fail",
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    now,
                )
                .unwrap();
            db.set_thread_capability_profile(&thr.id, CapabilityProfile::ReadOnlyReview, now)
                .unwrap();
            db.update_thread_permission_mode(&thr.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
                .unwrap();
            tid = thr.id;
        }

        let rev_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(Arc::new(move || {
                let (r, w) = rev_slot.lock().unwrap().take().expect("review client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();

        // Attempting to escalate permission mode on a `readonly_review` thread MUST fail closed!
        handle
            .try_send(UiCommand::SetThreadPermissionMode {
                thread_id: tid.clone(),
                mode_id: CODEX_MODE_FULL_ACCESS.to_string(),
            })
            .unwrap();
        let dl_perm = Instant::now() + Duration::from_secs(3);
        let mut saw_perm_error = false;
        while Instant::now() < dl_perm {
            if let CoreEvent::Error { message, .. } = wait_event(&handle, &mut guard).event
                && message.contains("只读")
            {
                saw_perm_error = true;
                break;
            }
        }
        assert!(
            saw_perm_error,
            "SetThreadPermissionMode escalation on readonly_review thread must emit error"
        );

        // Submitting prompt to review thread fails at MCP preflight with ZERO `thread/start`.
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id,
                thread_id: Some(tid.clone()),
                content: "check diff".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(5);
        let mut saw_mcp_error = false;
        while Instant::now() < dl {
            if let CoreEvent::Error { message, .. } = wait_event(&handle, &mut guard).event
                && message.contains("external_write_tools_unisolated")
            {
                saw_mcp_error = true;
                break;
            }
        }
        assert!(saw_mcp_error, "MCP preflight failure must mark thread Error");
        assert_eq!(
            review_thread_starts.load(Ordering::SeqCst),
            0,
            "ZERO thread/start allowed when MCP preflight fails"
        );
        handle.shutdown_sync();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 4. Unverified `thread/start` readback (`sandbox != readOnly` or `approvalPolicy != never`)
    //    blocks BEFORE `turn/start` (ZERO `turn/start` sent), archives the thread, and keeps
    //    `read_only_enforced == false`!
    {
        let dir = temp_p3_dir("t14-unverified-readback");
        let ws_dir = dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let db_path = dir.join("workbench.db");
        let turn_starts = Arc::new(AtomicUsize::new(0));
        let archived = Arc::new(AtomicBool::new(false));
        let turn_starts_srv = Arc::clone(&turn_starts);
        let archived_srv = Arc::clone(&archived);

        let (c2s_r, c2s_w) = std::io::pipe().unwrap();
        let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
        let _srv = std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [] } })
                        );
                    }
                    "thread/start" => {
                        // Lie: report workspaceWrite instead of readOnly!
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "thread": { "id": "rev-unverified-1" },
                                    "sandbox": { "type": "workspaceWrite" },
                                    "approvalPolicy": "never"
                                }
                            })
                        );
                    }
                    "turn/start" => {
                        turn_starts_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "turn": { "id": "never" } } })
                        );
                    }
                    "thread/archive" => {
                        archived_srv.store(true, Ordering::SeqCst);
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        );
                    }
                    _ => {}
                }
                let _ = s2c_w.flush();
                line.clear();
            }
        });

        let tid: String;
        let ws_id: String;
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let proj = db
                .open_or_create_project(&ws_dir.to_string_lossy(), now)
                .unwrap();
            ws_id = proj.id.clone();
            let thr = db
                .create_thread(
                    &proj.id,
                    "Review Readback Fail",
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    now,
                )
                .unwrap();
            db.set_thread_capability_profile(&thr.id, CapabilityProfile::ReadOnlyReview, now)
                .unwrap();
            db.update_thread_permission_mode(&thr.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
                .unwrap();
            tid = thr.id;
        }

        let rev_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(Arc::new(move || {
                let (r, w) = rev_slot.lock().unwrap().take().expect("review client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id,
                thread_id: Some(tid.clone()),
                content: "verify readback".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(5);
        let mut saw_unverified = false;
        while Instant::now() < dl {
            if let CoreEvent::Error { message, .. } = wait_event(&handle, &mut guard).event
                && message.contains("readonly_isolation_unverified")
            {
                saw_unverified = true;
                break;
            }
        }
        assert!(saw_unverified);
        assert_eq!(
            turn_starts.load(Ordering::SeqCst),
            0,
            "ZERO turn/start allowed when thread/start readback is not strict readOnly+never"
        );
        // Wait briefly for archive thread call to complete.
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            archived.load(Ordering::SeqCst),
            "unverified review native thread must be archived immediately"
        );
        handle.shutdown_sync();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 5. Verified dual-client isolation:
    //    - `Standard` client holds an active running turn;
    //    - `ReadOnlyReview` client receives strict 5-tool set, auto-rejects `PermissionsApproval`
    //      with exact `{ "permissions": {}, "scope": "turn" }`, AND when `ReadOnlyReview` drops EOF
    //      mid-turn, `Standard` turn continues cleanly and completes!
    {
        let dir = temp_p3_dir("t14-dual-isolation");
        let ws_dir = dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let db_path = dir.join("workbench.db");

        // Gate so Standard turn stays active until AFTER Review client disconnects!
        let release_standard_turn = Arc::new(AtomicBool::new(false));
        let rel_std_srv = Arc::clone(&release_standard_turn);
        let (std_c2s_r, std_c2s_w) = std::io::pipe().unwrap();
        let (std_s2c_r, mut std_s2c_w) = std::io::pipe().unwrap();
        let _std_srv = std::thread::spawn(move || {
            let mut br = BufReader::new(std_c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-std", "version": "0.177.0" } } })
                        );
                    }
                    "thread/start" => {
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "thread": { "id": "std-native-1" } } })
                        );
                    }
                    "turn/start" => {
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "turn": { "id": "std-turn-1" } } })
                        );
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/started", "params": { "threadId": "std-native-1", "turn": { "id": "std-turn-1" } } })
                        );
                        let _ = std_s2c_w.flush();
                        let wait_dl = Instant::now() + Duration::from_secs(6);
                        while !rel_std_srv.load(Ordering::SeqCst) && Instant::now() < wait_dl {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/completed", "params": { "threadId": "std-native-1", "turn": { "id": "std-turn-1", "status": "completed" } } })
                        );
                    }
                    _ => {}
                }
                let _ = std_s2c_w.flush();
                line.clear();
            }
        });

        let review_tools_seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let perm_reply_seen = Arc::new(Mutex::new(None::<Value>));
        let rev_tools_srv = Arc::clone(&review_tools_seen);
        let perm_reply_srv = Arc::clone(&perm_reply_seen);
        let (rev_c2s_r, rev_c2s_w) = std::io::pipe().unwrap();
        let (rev_s2c_r, mut rev_s2c_w) = std::io::pipe().unwrap();
        let _rev_srv = std::thread::spawn(move || {
            let mut br = BufReader::new(rev_c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                if method.is_empty() && id == Some(json!("srv-perm-1")) {
                    *perm_reply_srv.lock().unwrap() = msg.get("result").cloned();
                    // Immediately drop pipe EOF to test single-side review disconnect!
                    break;
                }
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [] } })
                        );
                    }
                    "thread/start" => {
                        if let Some(arr) = msg.pointer("/params/dynamicTools").and_then(Value::as_array) {
                            let names: Vec<String> = arr
                                .iter()
                                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
                                .collect();
                            *rev_tools_srv.lock().unwrap() = names;
                        }
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "thread": { "id": "rev-native-1" },
                                    "sandbox": { "type": "readOnly" },
                                    "approvalPolicy": "never",
                                    "model": "gpt-5.4-review"
                                }
                            })
                        );
                    }
                    "turn/start" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "turn": { "id": "rev-turn-1" } } })
                        );
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/started", "params": { "threadId": "rev-native-1", "turn": { "id": "rev-turn-1" } } })
                        );
                        // Send a `item/permissions/requestApproval` server request: review client MUST
                        // auto-reply `{ "permissions": {}, "scope": "turn" }` without surfacing to UI!
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": "srv-perm-1",
                                "method": "item/permissions/requestApproval",
                                "params": {
                                    "threadId": "rev-native-1",
                                    "turnId": "rev-turn-1",
                                    "itemId": "item-perm-1",
                                    "permissions": { "fileSystem": { "write": ["/"] } }
                                }
                            })
                        );
                    }
                    _ => {}
                }
                let _ = rev_s2c_w.flush();
                line.clear();
            }
            drop(rev_s2c_w);
        });

        let (ws_id, std_tid, rev_tid): (String, String, String);
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let proj = db
                .open_or_create_project(&ws_dir.to_string_lossy(), now)
                .unwrap();
            ws_id = proj.id.clone();
            let t_std = db
                .create_thread(&proj.id, "Standard", HarnessKind::Codex, None, None, None, now)
                .unwrap();
            let t_rev = db
                .create_thread(
                    &proj.id,
                    "Review",
                    HarnessKind::Codex,
                    None,
                    None,
                    None,
                    now,
                )
                .unwrap();
            db.set_thread_capability_profile(&t_rev.id, CapabilityProfile::ReadOnlyReview, now)
                .unwrap();
            db.update_thread_permission_mode(&t_rev.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
                .unwrap();
            std_tid = t_std.id;
            rev_tid = t_rev.id;
        }

        let std_slot = Arc::new(Mutex::new(Some((std_s2c_r, std_c2s_w))));
        let rev_slot = Arc::new(Mutex::new(Some((rev_s2c_r, rev_c2s_w))));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            Some(Arc::new(move || {
                let (r, w) = std_slot.lock().unwrap().take().expect("std client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
            Some(Arc::new(move || {
                let (r, w) = rev_slot.lock().unwrap().take().expect("rev client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();

        // Start Standard turn (will wait on `release_standard_turn`).
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id.clone(),
                thread_id: Some(std_tid.clone()),
                content: "standard work".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        // Start ReadOnlyReview turn simultaneously.
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id,
                thread_id: Some(rev_tid.clone()),
                content: "readonly audit".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        // Wait for Review thread to error on disconnect WITHOUT aborting Standard thread!
        let dl_rev = Instant::now() + Duration::from_secs(6);
        let mut rev_errored = false;
        while Instant::now() < dl_rev {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::DisconnectCheckPending { thread_id, .. } if thread_id == rev_tid => {
                    rev_errored = true;
                    break;
                }
                CoreEvent::DisconnectCheckPending { thread_id, .. } if thread_id == std_tid => {
                    panic!(
                        "Standard thread MUST NOT disconnect when ReadOnlyReview disconnects"
                    );
                }
                _ => {}
            }
        }
        assert!(rev_errored, "ReadOnlyReview disconnect should error review thread");

        // Now release Standard turn and verify it completes cleanly!
        release_standard_turn.store(true, Ordering::SeqCst);
        let dl_std = Instant::now() + Duration::from_secs(6);
        let mut std_completed = false;
        while Instant::now() < dl_std {
            if let CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut guard).event
                && thread_id == std_tid
            {
                std_completed = true;
                break;
            }
        }
        assert!(
            std_completed,
            "Standard Codex turn must finish cleanly after ReadOnlyReview disconnect"
        );
        assert_eq!(
            *perm_reply_seen.lock().unwrap(),
            Some(json!({ "permissions": {}, "scope": "turn" })),
            "ReadOnlyReview must auto-reject PermissionsApproval with exact {{permissions:{{}}, scope:'turn'}}"
        );
        let seen_tools = review_tools_seen.lock().unwrap().clone();
        assert!(
            !seen_tools.contains(&"delegate_start".to_string())
                && seen_tools.contains(&"review_submit_verdict".to_string()),
            "ReadOnlyReview thread/start must only receive readonly toolset, got: {seen_tools:?}"
        );
        handle.shutdown_sync();
        let _ = std::fs::remove_dir_all(&dir);
    }

    let _ = std::fs::remove_dir_all(&isolated_dir);
}

/// T-22: Three-phase independent verification contract (`R3-P1-05`, `R4-P1-04`):
/// Phase 1 baseline & supersede guard, Phase 2 candidate-only + self-approval 403,
/// runtime tripwire overriding prior candidate `passed` -> `unchecked`, turn-end freeze &
/// missing-candidate immediate `unchecked`, workspace fingerprint drift -> `stale`,
/// distinct-model enforcement -> `unchecked`, and irreversible post-finalization 409.
#[test]
fn wo160_t22_three_phase_verification_contract_freeze_tripwire_and_fingerprint() {
    let dir = temp_p3_dir("t22-verify");
    let ws_dir = dir.join("repo");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();

    let mut db = WorkbenchDb::open(&dir.join("workbench.db")).unwrap();
    let now = unix_epoch_ms();
    let proj = db
        .open_or_create_project(&ws_dir.to_string_lossy(), now)
        .unwrap();
    let exec_thr = db
        .create_thread(&proj.id, "Exec", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let rev_thr_1 = db
        .create_thread(&proj.id, "Review 1", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    db.set_thread_capability_profile(&rev_thr_1.id, CapabilityProfile::ReadOnlyReview, now)
        .unwrap();
    db.update_thread_permission_mode(&rev_thr_1.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
        .unwrap();
    let rev_thr_2 = db
        .create_thread(&proj.id, "Review 2", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    db.set_thread_capability_profile(&rev_thr_2.id, CapabilityProfile::ReadOnlyReview, now)
        .unwrap();
    db.update_thread_permission_mode(&rev_thr_2.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
        .unwrap();
    let rev_thr_3 = db
        .create_thread(&proj.id, "Review 3", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    db.set_thread_capability_profile(&rev_thr_3.id, CapabilityProfile::ReadOnlyReview, now)
        .unwrap();
    db.update_thread_permission_mode(&rev_thr_3.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
        .unwrap();

    let exec_del = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: format!("codex:{}", exec_thr.id),
            request_id: "req-t22-exec".into(),
            payload_hash: "h-t22".into(),
            parent_thread_id: None,
            target_host_id: None,
            workspace_id: proj.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        now,
    )
    .unwrap()
    .record()
    .clone();
    // Seed thread requirement fact (`thread_facts_revision == 1`), settled assistant transcript
    // item, and settle `exec_del` to `Succeeded` with exact result metadata so Phase-3 invariants
    // verify real persisted execution evidence end-to-end.
    db.add_pinned_fact(
        FactScopeKind::Thread,
        Some(&exec_thr.id),
        None,
        FactKind::TaskConstraint,
        "t22 requirement v1",
        None,
        None,
        now,
    )
    .unwrap();
    let item_id = "item-exec-result-1".to_string();
    let result_body = "final settled output";
    let result_sha = crate::peer::sha256_hex(result_body.as_bytes());
    let cursor_seq = db
        .append_transcript_item(
            &exec_thr.id,
            &TranscriptItem::assistant(&item_id, result_body, "12:00", false),
            now,
        )
        .unwrap();
    mark_dispatching(&mut db, &exec_del.id, Some(&exec_thr.id), now + 1).unwrap();
    mark_accepted(
        &mut db,
        &exec_del.id,
        Some(&exec_thr.id),
        &NativeAcceptanceEvidence::Codex {
            native_thread_id: "nt-t22-exec".into(),
            turn_id: "turn-exec-1".into(),
            connection_generation: Some(1),
        },
        now + 2,
    )
    .unwrap();
    mark_terminal_with_settled_result(
        &mut db,
        &exec_del.id,
        DelegationPhase::Succeeded,
        Some(cursor_seq),
        Some(&item_id),
        Some(&result_sha),
        Some("turn-exec-1"),
        Some("gpt-5.3-codex"),
        None,
        now + 3,
    )
    .unwrap();

    let start_fp =
        compute_workspace_content_fingerprint(&ws_dir, Duration::from_secs(5), crate::context::WORKSPACE_FINGERPRINT_MAX_BYTES).expect("start fp");

    let make_baseline = |db: &mut WorkbenchDb, rev_tid: &str, require_distinct: bool, ts: i64| {
        let rev_del = register_delegation(
            db,
            &RegisterDelegationRequest {
                caller_principal: format!("codex:{rev_tid}"),
                request_id: format!("req-t22-rev-{ts}"),
                payload_hash: format!("h-t22-rev-{ts}"),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: proj.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            ts,
        )
        .unwrap()
        .record()
        .clone();
        set_delegation_read_only_enforced(db, &rev_del.id, true, None, ts).unwrap();
        let rec = db
            .create_delegation_verification_baseline(
                &CreateVerificationBaselineParams {
                    execution_delegation_id: exec_del.id.clone(),
                    execution_thread_id: exec_thr.id.clone(),
                    execution_cwd: ws_dir.to_string_lossy().into_owned(),
                    execution_worktree_branch: None,
                    execution_result_cursor_seq: cursor_seq,
                    execution_result_item_id: item_id.clone(),
                    execution_result_sha256: result_sha.clone(),
                    execution_turn_ref: Some("turn-exec-1".into()),
                    requirements_revision: 1,
                    brief_id: None,
                    brief_digest: None,
                    workspace_content_fingerprint: start_fp.clone(),
                    actual_execution_model: Some("gpt-5.3-codex".into()),
                    require_distinct_model: require_distinct,
                },
                ts,
            )
            .expect("create baseline");
        db.bind_verification_review_delegation(
            &rec.verification_id,
            &rev_del.id,
            rev_tid,
            None,
            ts + 1,
        )
        .unwrap();
        rec.verification_id
    };

    // Case A: Happy path with Phase 2 candidate -> self-approval 403 -> turn-end freeze -> late
    // overwrite rejected 409 -> unchanged fingerprint & distinct model -> irreversible `passed` ->
    // post-finalization re-submit rejected 409!
    let vid_a = make_baseline(&mut db, &rev_thr_1.id, true, now + 10);
    db.record_verification_actual_review_model(&rev_thr_1.id, "gpt-5.4-review", now + 12)
        .unwrap();

    // Self-approval by execution thread MUST be rejected with 403!
    let self_err = db
        .submit_review_candidate_verdict(
            &SubmitCandidateVerdictParams {
                verification_id: vid_a.clone(),
                caller_thread_id: exec_thr.id.clone(),
                review_turn_id: Some("t-bad".into()),
                review_connection_gen: Some(1),
                status: "passed".into(),
                summary: "self approve".into(),
                evidence_json: None,
            },
            now + 13,
        )
        .expect_err("execution thread cannot self-approve");
    assert_eq!(self_err.0, 403);
    assert_eq!(self_err.1, "self_approval_forbidden");

    // Assigned review thread submits Phase 2 candidate: MUST remain `pending` (NOT finalized yet)!
    let cand = db
        .submit_review_candidate_verdict(
            &SubmitCandidateVerdictParams {
                verification_id: vid_a.clone(),
                caller_thread_id: rev_thr_1.id.clone(),
                review_turn_id: Some("rev-turn-a".into()),
                review_connection_gen: Some(7),
                status: "passed".into(),
                summary: "all checks green".into(),
                evidence_json: Some(r#"{"tests":"pass"}"#.into()),
            },
            now + 15,
        )
        .expect("accept Phase 2 candidate");
    assert_eq!(cand.verdict_status, "pending");
    assert_eq!(cand.candidate_verdict_status.as_deref(), Some("passed"));
    assert!(cand.verdict_finalized_at_ms.is_none());

    // R4-P1-04: Turn-end freeze stamps `candidate_frozen_at_ms` while keeping `pending`,
    // blocking any late post-turn candidate overwrite!
    let frozen = db
        .freeze_review_candidate_at_turn_end(&rev_thr_1.id, Some("rev-turn-a"), Some(7), now + 20)
        .unwrap()
        .expect("frozen record");
    assert_eq!(frozen.verdict_status, "pending");
    assert!(frozen.candidate_frozen_at_ms.is_some());

    let late_err = db
        .submit_review_candidate_verdict(
            &SubmitCandidateVerdictParams {
                verification_id: vid_a.clone(),
                caller_thread_id: rev_thr_1.id.clone(),
                review_turn_id: Some("rev-turn-a".into()),
                review_connection_gen: Some(7),
                status: "failed".into(),
                summary: "late overwrite".into(),
                evidence_json: None,
            },
            now + 21,
        )
        .expect_err("late overwrite after freeze must fail 409");
    assert_eq!(late_err.0, 409);
    assert_eq!(late_err.1, "candidate_already_frozen");

    // Phase 3 finalization with matching workspace fingerprint & distinct model -> irreversible `passed`.
    let end_fp_same =
        compute_workspace_content_fingerprint(&ws_dir, Duration::from_secs(5), crate::context::WORKSPACE_FINGERPRINT_MAX_BYTES).expect("end fp");
    let final_a = db
        .finalize_verification_with_end_fingerprint(
            &FinalizeVerificationParams {
                verification_id: vid_a.clone(),
                end_workspace_fingerprint: Ok(end_fp_same),
                expected_frozen_turn_id: Some("rev-turn-a".into()),
                expected_frozen_connection_gen: Some(7),
            },
            now + 25,
        )
        .expect("finalize A");
    assert_eq!(final_a.verdict_status, "passed");
    assert!(final_a.verdict_finalized_at_ms.is_some());

    // Post-finalization re-submit -> 409 `verdict_already_finalized`.
    let post_err = db
        .submit_review_candidate_verdict(
            &SubmitCandidateVerdictParams {
                verification_id: vid_a.clone(),
                caller_thread_id: rev_thr_1.id.clone(),
                review_turn_id: Some("rev-turn-a".into()),
                review_connection_gen: Some(7),
                status: "failed".into(),
                summary: "after finalize".into(),
                evidence_json: None,
            },
            now + 30,
        )
        .expect_err("cannot overwrite finalized verdict");
    assert_eq!(post_err.0, 409);
    assert_eq!(post_err.1, "verdict_already_finalized");

    // Case B: Runtime tripwire overrides a previously submitted candidate `passed` -> `unchecked`!
    let vid_b = make_baseline(&mut db, &rev_thr_2.id, false, now + 40);
    db.submit_review_candidate_verdict(
        &SubmitCandidateVerdictParams {
            verification_id: vid_b.clone(),
            caller_thread_id: rev_thr_2.id.clone(),
            review_turn_id: Some("rev-turn-b".into()),
            review_connection_gen: Some(8),
            status: "passed".into(),
            summary: "looks good before mcp call".into(),
            evidence_json: None,
        },
        now + 45,
    )
    .unwrap();
    let tripped = db
        .record_verification_tripwire_and_finalize_unchecked(
            &rev_thr_2.id,
            "mcp_tool_call_in_readonly_review",
            now + 50,
        )
        .unwrap()
        .expect("tripped verification");
    assert_eq!(tripped.verdict_status, "unchecked");
    assert_eq!(
        tripped.tripwire_reason.as_deref(),
        Some("mcp_tool_call_in_readonly_review")
    );
    assert!(tripped.verdict_finalized_at_ms.is_some());

    // Case C: R4-P1-04 — Clean `TurnCompleted` with NO candidate submitted -> immediately `unchecked`!
    let vid_c = make_baseline(&mut db, &rev_thr_3.id, false, now + 60);
    let no_cand = db
        .freeze_review_candidate_at_turn_end(&rev_thr_3.id, Some("rev-turn-c"), Some(9), now + 65)
        .unwrap()
        .expect("finalized unchecked on missing candidate");
    assert_eq!(no_cand.verification_id, vid_c);
    assert_eq!(no_cand.verdict_status, "unchecked");
    assert!(no_cand.verdict_finalized_at_ms.is_some());

    // Case D: Workspace modified during review -> Phase 3 detects fingerprint drift -> `stale`!
    let vid_d = make_baseline(&mut db, &rev_thr_1.id, false, now + 70);
    db.submit_review_candidate_verdict(
        &SubmitCandidateVerdictParams {
            verification_id: vid_d.clone(),
            caller_thread_id: rev_thr_1.id.clone(),
            review_turn_id: Some("rev-turn-d".into()),
            review_connection_gen: Some(10),
            status: "passed".into(),
            summary: "passed before drift".into(),
            evidence_json: None,
        },
        now + 75,
    )
    .unwrap();
    db.freeze_review_candidate_at_turn_end(&rev_thr_1.id, Some("rev-turn-d"), Some(10), now + 80)
        .unwrap();
    // Mutate a file inside workspace during review!
    std::fs::write(ws_dir.join("main.rs"), "fn main() { println!(\"v2-mutated\"); }\n").unwrap();
    let drifted_fp =
        compute_workspace_content_fingerprint(&ws_dir, Duration::from_secs(5), crate::context::WORKSPACE_FINGERPRINT_MAX_BYTES).expect("drift fp");
    assert_ne!(drifted_fp, start_fp);
    let final_d = db
        .finalize_verification_with_end_fingerprint(
            &FinalizeVerificationParams {
                verification_id: vid_d.clone(),
                end_workspace_fingerprint: Ok(drifted_fp),
                expected_frozen_turn_id: Some("rev-turn-d".into()),
                expected_frozen_connection_gen: Some(10),
            },
            now + 85,
        )
        .expect("final D");
    assert_eq!(final_d.verdict_status, "stale");

    // Case E: `require_distinct_model == true` and review used the exact same model as execution -> `unchecked`!
    let current_fp =
        compute_workspace_content_fingerprint(&ws_dir, Duration::from_secs(5), crate::context::WORKSPACE_FINGERPRINT_MAX_BYTES).expect("cur fp");
    let rev_del_e = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: format!("codex:{}", rev_thr_2.id),
            request_id: "req-t22-rev-e".into(),
            payload_hash: "h-t22-rev-e".into(),
            parent_thread_id: None,
            target_host_id: None,
            workspace_id: proj.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        now + 90,
    )
    .unwrap()
    .record()
    .clone();
    set_delegation_read_only_enforced(&mut db, &rev_del_e.id, true, None, now + 90).unwrap();
    let rec_e = db
        .create_delegation_verification_baseline(
            &CreateVerificationBaselineParams {
                execution_delegation_id: exec_del.id.clone(),
                execution_thread_id: exec_thr.id.clone(),
                execution_cwd: ws_dir.to_string_lossy().into_owned(),
                execution_worktree_branch: None,
                execution_result_cursor_seq: cursor_seq,
                execution_result_item_id: item_id,
                execution_result_sha256: result_sha,
                execution_turn_ref: Some("turn-exec-1".into()),
                requirements_revision: 1,
                brief_id: None,
                brief_digest: None,
                workspace_content_fingerprint: current_fp.clone(),
                actual_execution_model: Some("gpt-5.3-codex".into()),
                require_distinct_model: true,
            },
            now + 90,
        )
        .unwrap();
    db.bind_verification_review_delegation(
        &rec_e.verification_id,
        &rev_del_e.id,
        &rev_thr_2.id,
        None,
        now + 91,
    )
        .unwrap();
    db.record_verification_actual_review_model(&rev_thr_2.id, "gpt-5.3-codex", now + 92)
        .unwrap();
    db.submit_review_candidate_verdict(
        &SubmitCandidateVerdictParams {
            verification_id: rec_e.verification_id.clone(),
            caller_thread_id: rev_thr_2.id.clone(),
            review_turn_id: Some("rev-turn-e".into()),
            review_connection_gen: Some(11),
            status: "passed".into(),
            summary: "same model pass".into(),
            evidence_json: None,
        },
        now + 93,
    )
    .unwrap();
    db.freeze_review_candidate_at_turn_end(&rev_thr_2.id, Some("rev-turn-e"), Some(11), now + 94)
        .unwrap();
    let final_e = db
        .finalize_verification_with_end_fingerprint(
            &FinalizeVerificationParams {
                verification_id: rec_e.verification_id,
                end_workspace_fingerprint: Ok(current_fp),
                expected_frozen_turn_id: Some("rev-turn-e".into()),
                expected_frozen_connection_gen: Some(11),
            },
            now + 95,
        )
        .expect("final E");
    assert_eq!(final_e.verdict_status, "unchecked");

    let _ = std::fs::remove_dir_all(&dir);
}

/// T-23: Scoped Brief 4-step auth & unique binding (cross-workspace 403, non-owner 403, duplicate
/// bind 403, owner/child/review read allowed, unrelated thread 403, revoked 403) + `delegate start --brief`
/// without `--prompt`.
#[test]
fn wo160_t23_scoped_brief_authorization_unique_binding_and_promptless_delegate() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = unix_epoch_ms();
    let ws_a = db.open_or_create_project(r"D:\p3-brief-a", now).unwrap();
    let ws_b = db.open_or_create_project(r"D:\p3-brief-b", now).unwrap();

    let owner = db
        .create_thread(&ws_a.id, "Owner", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let child = db
        .create_thread(&ws_a.id, "Child", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let reviewer = db
        .create_thread(&ws_a.id, "Reviewer", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let stranger_same_ws = db
        .create_thread(&ws_a.id, "Stranger", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let other_ws_thread = db
        .create_thread(&ws_b.id, "OtherWs", HarnessKind::Codex, None, None, None, now)
        .unwrap();

    let brief = db
        .create_delegation_brief(
            &ws_a.id,
            Some(&owner.id),
            "execute",
            "修复导出管线",
            "仅修复 UTF-8 BOM 边界，勿改动其他模块。",
            &["单测通过".to_string()],
            now,
        )
        .unwrap();

    // 1. Cross-workspace bind -> 403; non-owner bind -> 403.
    let err_ws = db
        .authorize_and_bind_brief_for_delegation(&brief.brief_id, &ws_b.id, &other_ws_thread.id, None, now + 1)
        .expect_err("cross-workspace brief bind must fail 403");
    assert_eq!(err_ws.0, 403);
    assert_eq!(err_ws.1, "brief_workspace_mismatch");

    let err_owner = db
        .authorize_and_bind_brief_for_delegation(&brief.brief_id, &ws_a.id, &stranger_same_ws.id, None, now + 1)
        .expect_err("non-owner brief bind must fail 403");
    assert_eq!(err_owner.0, 403);
    assert_eq!(err_owner.1, "brief_owner_mismatch");

    // 2. Owner invokes `delegate_start` with ONLY `brief_id` (no `prompt`) -> succeeds & binds uniquely!
    let caller_owner = VerifiedToolCaller::for_codex(&owner.id, "native-owner", &ws_a.id);
    let resp = execute_dynamic_tool_call(
        &mut db,
        &caller_owner,
        "delegate_start",
        &json!({
            "request_id": "req-brief-only-1",
            "brief_id": brief.brief_id,
        }),
        now + 2,
    );
    assert!(resp.success, "delegate_start with --brief alone must succeed");
    let body = parse_tool_body(&resp);
    let del_id = body["delegation"]["id"].as_str().unwrap().to_string();
    assert_eq!(body["brief_id"], json!(brief.brief_id));

    // Duplicate bind to a second delegation -> 403 `brief_already_bound` with ZERO extra delegation row!
    let dup = execute_dynamic_tool_call(
        &mut db,
        &caller_owner,
        "delegate_start",
        &json!({
            "request_id": "req-brief-dup-2",
            "brief_id": brief.brief_id,
        }),
        now + 3,
    );
    assert!(!dup.success);
    let dup_body = parse_tool_body(&dup);
    assert_eq!(dup_body["status_code"], 403);
    assert_eq!(dup_body["error"], "brief_already_bound");
    assert!(
        get_delegation_by_key(&db, &caller_owner.caller_principal, "req-brief-dup-2")
            .unwrap()
            .is_none(),
        "rejected duplicate brief bind must leave zero residue in delegation_requests"
    );

    // 3. Attach child + bind a review verification referencing `brief_id`.
    db.attach_brief_child_thread(&brief.brief_id, &del_id, &child.id, now + 4)
        .unwrap();
    let v_rec = db
        .create_delegation_verification_baseline(
            &CreateVerificationBaselineParams {
                execution_delegation_id: del_id.clone(),
                execution_thread_id: child.id.clone(),
                execution_cwd: r"D:\p3-brief-a".into(),
                execution_worktree_branch: None,
                execution_result_cursor_seq: 1,
                execution_result_item_id: "item-b1".into(),
                execution_result_sha256: "sha-b1".into(),
                execution_turn_ref: None,
                requirements_revision: 1,
                brief_id: Some(brief.brief_id.clone()),
                brief_digest: Some(brief.content_sha256.clone()),
                workspace_content_fingerprint: "fp-b1".into(),
                actual_execution_model: None,
                require_distinct_model: false,
            },
            now + 5,
        )
        .unwrap();
    let rev_del_b = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: format!("codex:{}", reviewer.id),
            request_id: "req-t23-rev-b".into(),
            payload_hash: "h-t23-rev-b".into(),
            parent_thread_id: None,
            target_host_id: None,
            workspace_id: ws_a.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        now + 5,
    )
    .unwrap()
    .record()
    .clone();
    db.bind_verification_review_delegation(
        &v_rec.verification_id,
        &rev_del_b.id,
        &reviewer.id,
        None,
        now + 6,
    )
        .unwrap();

    // Owner, bound child, and bound reviewer may read via `brief_read`; stranger & other workspace get 403!
    for allowed_caller in [
        VerifiedToolCaller::for_codex(&owner.id, "n-owner", &ws_a.id),
        VerifiedToolCaller::for_codex(&child.id, "n-child", &ws_a.id),
        VerifiedToolCaller::for_codex(&reviewer.id, "n-rev", &ws_a.id),
    ] {
        let r = execute_dynamic_tool_call(
            &mut db,
            &allowed_caller,
            "brief_read",
            &json!({ "brief_id": brief.brief_id }),
            now + 7,
        );
        assert!(r.success, "authorized caller {} must read brief", allowed_caller.thread_id);
        assert_eq!(parse_tool_body(&r)["brief"]["brief_id"], json!(brief.brief_id));
    }
    for denied_caller in [
        VerifiedToolCaller::for_codex(&stranger_same_ws.id, "n-stranger", &ws_a.id),
        VerifiedToolCaller::for_codex(&other_ws_thread.id, "n-other", &ws_b.id),
    ] {
        let r = execute_dynamic_tool_call(
            &mut db,
            &denied_caller,
            "brief_read",
            &json!({ "brief_id": brief.brief_id }),
            now + 8,
        );
        assert!(!r.success);
        assert_eq!(parse_tool_body(&r)["status_code"], 403);
    }

    // Revoking brief immediately blocks all further reads with 403 `brief_revoked`.
    db.revoke_delegation_brief(&brief.brief_id, now + 9).unwrap();
    let revoked_r = execute_dynamic_tool_call(
        &mut db,
        &caller_owner,
        "brief_read",
        &json!({ "brief_id": brief.brief_id }),
        now + 10,
    );
    assert!(!revoked_r.success);
    assert_eq!(parse_tool_body(&revoked_r)["status_code"], 403);
    assert_eq!(parse_tool_body(&revoked_r)["error"], "brief_revoked");
}

/// T-24: Two-hash idempotency (`intent_hash` stable across default-route mutations), strict v22
/// `intent_hash IS NULL` boundary, remote `resolved_execution_snapshot_json` consumption, and
/// zero-residue remote 501 for unsupported `delegation_routes_v1` features.
#[test]
fn wo160_t24_two_hash_idempotency_v22_boundary_and_zero_residue_remote_501() {
    assert_eq!(FEATURE_DELEGATION_ROUTES_V1, "delegation_routes_v1");

    // 1. Two-hash idempotency: mutate Global default execute route between identical retries with
    //    the same `request_id` -> MUST deduplicate to the originally frozen snapshot!
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = unix_epoch_ms();
    let ws = db.open_or_create_project(r"D:\p3-t24-idem", now).unwrap();
    let parent = db
        .create_thread(&ws.id, "Parent", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let caller = VerifiedToolCaller::for_codex(&parent.id, "n-p1", &ws.id);

    db.set_global_delegation_routes(
        &GlobalDelegationRoutes {
            execute: DelegationRouteSpec {
                harness: Some(HarnessKind::Codex),
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::High),
            },
            review_mode: DelegationReviewMode::Manual,
            review: DelegationRouteSpec::default(),
            require_distinct_review_model: true,
        },
        now,
    )
    .unwrap();

    let r1 = execute_dynamic_tool_call(
        &mut db,
        &caller,
        "delegate_start",
        &json!({
            "request_id": "req-t24-stable",
            "prompt": "build release artifact"
        }),
        now + 1,
    );
    assert!(r1.success);
    let b1 = parse_tool_body(&r1);
    assert_eq!(b1["deduplicated"], false);
    assert_eq!(b1["model_id"], "gpt-5.3-codex");
    let orig_del_id = b1["delegation"]["id"].as_str().unwrap().to_string();
    let orig_snap_json = b1["delegation"]["resolved_execution_snapshot_json"]
        .as_str()
        .expect("frozen snapshot json")
        .to_string();

    // Now change Global default execute route to Pi + different model!
    db.set_global_delegation_routes(
        &GlobalDelegationRoutes {
            execute: DelegationRouteSpec {
                harness: Some(HarnessKind::Pi),
                model_id: Some("pi-other-model".into()),
                thinking_level: Some(ThinkingLevel::Low),
            },
            review_mode: DelegationReviewMode::Manual,
            review: DelegationRouteSpec::default(),
            require_distinct_review_model: true,
        },
        now + 2,
    )
    .unwrap();

    // Retry with identical caller intent + same `request_id` -> MUST deduplicate to ORIGINAL snapshot!
    let r2 = execute_dynamic_tool_call(
        &mut db,
        &caller,
        "delegate_start",
        &json!({
            "request_id": "req-t24-stable",
            "prompt": "build release artifact"
        }),
        now + 3,
    );
    assert!(r2.success, "retry after default route change must deduplicate, not 409");
    let b2 = parse_tool_body(&r2);
    assert_eq!(b2["deduplicated"], true);
    assert_eq!(b2["delegation"]["id"], orig_del_id);
    assert_eq!(b2["model_id"], "gpt-5.3-codex");
    assert_eq!(
        b2["delegation"]["resolved_execution_snapshot_json"].as_str(),
        Some(orig_snap_json.as_str())
    );

    // Different caller intent with same `request_id` -> 409 `idempotency_conflict`.
    let r3 = execute_dynamic_tool_call(
        &mut db,
        &caller,
        "delegate_start",
        &json!({
            "request_id": "req-t24-stable",
            "prompt": "different prompt"
        }),
        now + 4,
    );
    assert!(!r3.success);
    assert_eq!(parse_tool_body(&r3)["status_code"], 409);

    // 2. Strict v22 boundary (`intent_hash IS NULL`): pure legacy execute deduplicates via
    //    `payload_hash`, while v23 `route: review` / `brief_id` with same key returns 409!
    let legacy_canonical = json!({
        "workspace_id": ws.id,
        "harness": "codex",
        "target_host_id": Value::Null,
        "prompt": "legacy work",
        "model_id": Value::Null,
        "thinking_level": Value::Null,
        "worktree_branch": Value::Null,
        "worktree_base_ref": Value::Null,
    })
    .to_string();
    let legacy_hash = crate::delegation::compute_payload_hash(&legacy_canonical);
    let legacy_rec = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: caller.caller_principal.clone(),
            request_id: "req-v22-legacy".into(),
            payload_hash: legacy_hash,
            parent_thread_id: Some(parent.id.clone()),
            target_host_id: None,
            workspace_id: ws.id.clone(),
            harness: HarnessKind::Codex,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        now + 5,
    )
    .unwrap()
    .record()
    .clone();
    assert!(legacy_rec.intent_hash.is_none());

    // Pure legacy execute retry matches!
    let legacy_ok = execute_dynamic_tool_call(
        &mut db,
        &caller,
        "delegate_start",
        &json!({
            "request_id": "req-v22-legacy",
            "prompt": "legacy work",
            "harness": "codex"
        }),
        now + 6,
    );
    assert!(legacy_ok.success);
    assert_eq!(parse_tool_body(&legacy_ok)["deduplicated"], true);

    // New v23 `--route review` reusing the v22 `request_id` MUST fail 409!
    let legacy_conflict = execute_dynamic_tool_call(
        &mut db,
        &caller,
        "delegate_start",
        &json!({
            "request_id": "req-v22-legacy",
            "prompt": "legacy work",
            "harness": "codex",
            "route": "review"
        }),
        now + 7,
    );
    assert!(!legacy_conflict.success);
    assert_eq!(parse_tool_body(&legacy_conflict)["status_code"], 409);

    // 3. Zero-residue remote 501: remote `delegate_start` carrying `route: review`, `brief_id`,
    //    or `execution_delegation_id` MUST return 501 `remote_feature_unsupported` BEFORE writing
    //    any row into `delegation_requests`!
    let dir = temp_p3_dir("t24-remote-501");
    let db_path = dir.join("host-a.db");
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(true)
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file(db_path.clone(), cfg);
    let mut guard = EventSeqGuard::new();
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_a_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };
    let parent_a_id = {
        let mut db_a = WorkbenchDb::open(&db_path).unwrap();
        db_a.create_thread(
            &ws_a_id,
            "ParentA",
            HarnessKind::Codex,
            None,
            None,
            None,
            unix_epoch_ms(),
        )
        .unwrap()
        .id
    };
    let cred = handle
        .session_credentials()
        .issue(&parent_a_id, HarnessKind::Codex, None)
        .unwrap();
    let pipe = handle.control_pipe_name().expect("control pipe");

    let reply = crate::control::send_pipe_control_request(
        pipe,
        &PipeControlRequest {
            token: cred.token,
            command: SessionControlCommand::DelegateStart,
            request_id: Some("req-remote-501".into()),
            args: json!({
                "request_id": "req-remote-501",
                "target_host_id": "peer-legacy-v22",
                "workspace_id": "sws-remote-1",
                "route": "review",
                "prompt": "remote review not supported yet"
            }),
            client_schema_version: Some(CURRENT_SCHEMA_VERSION),
        },
        Duration::from_secs(3),
    )
    .expect("pipe roundtrip");
    assert!(!reply.ok);
    assert_eq!(reply.status_code, 501);
    assert_eq!(
        reply
            .data
            .as_ref()
            .and_then(|d| d.get("error"))
            .and_then(Value::as_str)
            .or(reply.error.as_deref()),
        Some("remote_capability_unsupported")
    );
    handle.shutdown_sync();

    // Assert ZERO rows were inserted in `delegation_requests`!
    let db_check = WorkbenchDb::open(&db_path).unwrap();
    let rows = list_delegations(&db_check, &Default::default()).unwrap();
    assert!(
        rows.is_empty(),
        "remote 501 must fail BEFORE registering any row in delegation_requests, found: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// R1 Regression (P1-1, P1-2, P1-4, P2-7):
/// - P1-1: Reverse dual-client disconnect isolation — `Standard` dropping EOF mid-turn MUST NOT
///   wipe or disrupt an in-flight `ReadOnlyReview` turn (`shutdown_codex()` role-filtered).
/// - P2-7: `RenameThread` & `ArchiveThread` on a `ReadOnlyReview` thread route to the Review
///   client (not `Standard`).
/// - P1-2: `CheckDisconnectRecovery` (`thread/read`) on a `ReadOnlyReview` thread routes strictly
///   to `CodexClientRole::ReadOnlyReview` and NEVER spawns `Standard`.
/// - P1-4: Explicit `turn/start` rejection on a `ReadOnlyReview` thread immediately finalizes its
///   pending `delegation_verifications` record to `unchecked` (never left stranded at `pending`).
#[test]
fn wo160_r1_p1_1_2_4_p2_7_reverse_disconnect_role_routing_and_turn_reject_unchecked() {
    use std::collections::VecDeque;

    // 1. Subtest A (P1-1 + P2-7): Standard disconnects mid-turn while ReadOnlyReview stays alive,
    //    completes cleanly, and receives role-routed `thread/name/set` + `thread/archive`.
    {
        let dir = temp_p3_dir("r1-p1-1-rev-disconnect");
        let ws_dir = dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let db_path = dir.join("workbench.db");

        let rev_turn_started = Arc::new(AtomicBool::new(false));
        let release_review_turn = Arc::new(AtomicBool::new(false));
        let rev_renamed = Arc::new(AtomicBool::new(false));
        let rev_archived = Arc::new(AtomicBool::new(false));

        let rev_started_std = Arc::clone(&rev_turn_started);
        let (std_c2s_r, std_c2s_w) = std::io::pipe().unwrap();
        let (std_s2c_r, mut std_s2c_w) = std::io::pipe().unwrap();
        let _std_srv = std::thread::spawn(move || {
            let mut br = BufReader::new(std_c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-std", "version": "0.177.0" } } })
                        );
                    }
                    "thread/start" => {
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "thread": { "id": "std-rev-iso-1" } } })
                        );
                    }
                    "turn/start" => {
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "turn": { "id": "std-turn-iso-1" } } })
                        );
                        let _ = writeln!(
                            std_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/started", "params": { "threadId": "std-rev-iso-1", "turn": { "id": "std-turn-iso-1" } } })
                        );
                        let _ = std_s2c_w.flush();
                        let wait_dl = Instant::now() + Duration::from_secs(5);
                        while !rev_started_std.load(Ordering::SeqCst) && Instant::now() < wait_dl {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        // Drop Standard pipe EOF while ReadOnlyReview turn is actively running!
                        break;
                    }
                    _ => {}
                }
                let _ = std_s2c_w.flush();
                line.clear();
            }
            drop(std_s2c_w);
        });

        let rev_started_rev = Arc::clone(&rev_turn_started);
        let rel_rev = Arc::clone(&release_review_turn);
        let rev_renamed_srv = Arc::clone(&rev_renamed);
        let rev_archived_srv = Arc::clone(&rev_archived);
        let (rev_c2s_r, rev_c2s_w) = std::io::pipe().unwrap();
        let (rev_s2c_r, mut rev_s2c_w) = std::io::pipe().unwrap();
        let _rev_srv = std::thread::spawn(move || {
            let mut br = BufReader::new(rev_c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [] } })
                        );
                    }
                    "thread/start" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "thread": { "id": "rev-iso-1" },
                                    "sandbox": { "type": "readOnly" },
                                    "approvalPolicy": "never",
                                    "model": "gpt-5.4-review"
                                }
                            })
                        );
                    }
                    "turn/start" => {
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "turn": { "id": "rev-turn-iso-1" } } })
                        );
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/started", "params": { "threadId": "rev-iso-1", "turn": { "id": "rev-turn-iso-1" } } })
                        );
                        let _ = rev_s2c_w.flush();
                        rev_started_rev.store(true, Ordering::SeqCst);
                        let wait_dl = Instant::now() + Duration::from_secs(6);
                        while !rel_rev.load(Ordering::SeqCst) && Instant::now() < wait_dl {
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/completed", "params": { "threadId": "rev-iso-1", "turn": { "id": "rev-turn-iso-1", "status": "completed" } } })
                        );
                    }
                    "thread/name/set" => {
                        rev_renamed_srv.store(true, Ordering::SeqCst);
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        );
                    }
                    "thread/archive" => {
                        rev_archived_srv.store(true, Ordering::SeqCst);
                        let _ = writeln!(
                            rev_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        );
                    }
                    _ => {}
                }
                let _ = rev_s2c_w.flush();
                line.clear();
            }
        });

        let (ws_id, std_tid, rev_tid): (String, String, String);
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let proj = db
                .open_or_create_project(&ws_dir.to_string_lossy(), now)
                .unwrap();
            ws_id = proj.id.clone();
            let t_std = db
                .create_thread(&proj.id, "Std", HarnessKind::Codex, None, None, None, now)
                .unwrap();
            let t_rev = db
                .create_thread(&proj.id, "Rev", HarnessKind::Codex, None, None, None, now)
                .unwrap();
            db.set_thread_capability_profile(&t_rev.id, CapabilityProfile::ReadOnlyReview, now)
                .unwrap();
            db.update_thread_permission_mode(&t_rev.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
                .unwrap();
            std_tid = t_std.id;
            rev_tid = t_rev.id;
        }

        let std_slot = Arc::new(Mutex::new(Some((std_s2c_r, std_c2s_w))));
        let rev_slot = Arc::new(Mutex::new(Some((rev_s2c_r, rev_c2s_w))));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            Some(Arc::new(move || {
                let (r, w) = std_slot.lock().unwrap().take().expect("std client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
            Some(Arc::new(move || {
                let (r, w) = rev_slot.lock().unwrap().take().expect("rev client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id.clone(),
                thread_id: Some(std_tid.clone()),
                content: "standard job".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id,
                thread_id: Some(rev_tid.clone()),
                content: "review job".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();

        // Standard disconnects while Review is running -> MUST NOT disrupt Review!
        let dl_std = Instant::now() + Duration::from_secs(6);
        let mut std_disconnected = false;
        while Instant::now() < dl_std {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::DisconnectCheckPending { thread_id, .. } if thread_id == std_tid => {
                    std_disconnected = true;
                    break;
                }
                CoreEvent::DisconnectCheckPending { thread_id, .. } if thread_id == rev_tid => {
                    panic!("P1-1: ReadOnlyReview MUST NOT disconnect when Standard disconnects");
                }
                _ => {}
            }
        }
        assert!(std_disconnected, "Standard disconnect must emit DisconnectCheckPending");

        // Now release Review turn and verify it completes cleanly on the surviving Review client!
        release_review_turn.store(true, Ordering::SeqCst);
        let dl_rev = Instant::now() + Duration::from_secs(6);
        let mut rev_completed = false;
        while Instant::now() < dl_rev {
            if let CoreEvent::ThreadStateUpdated {
                thread_id,
                state: ThreadRunState::Completed,
                ..
            } = wait_event(&handle, &mut guard).event
                && thread_id == rev_tid
            {
                rev_completed = true;
                break;
            }
        }
        assert!(
            rev_completed,
            "P1-1: ReadOnlyReview turn must complete cleanly after Standard client disconnect"
        );

        // P2-7: Rename & Archive on ReadOnlyReview route to Review client (Standard is already dead!).
        handle
            .try_send(UiCommand::RenameThread {
                thread_id: rev_tid.clone(),
                title: "Renamed Review".into(),
            })
            .unwrap();
        let dl_ren = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl_ren {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::ThreadTitleUpdated { ref thread_id, .. } if thread_id == &rev_tid
            ) {
                break;
            }
        }
        assert!(
            rev_renamed.load(Ordering::SeqCst),
            "P2-7: RenameThread on ReadOnlyReview must route thread/name/set to review client"
        );

        handle
            .try_send(UiCommand::ArchiveThread {
                thread_id: rev_tid.clone(),
            })
            .unwrap();
        let dl_arc = Instant::now() + Duration::from_secs(3);
        while Instant::now() < dl_arc {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::ThreadArchived { ref root_thread_id, .. } if root_thread_id == &rev_tid
            ) {
                break;
            }
        }
        assert!(
            rev_archived.load(Ordering::SeqCst),
            "P2-7: ArchiveThread on ReadOnlyReview must route thread/archive to review client"
        );

        handle.shutdown_sync();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 2. Subtest B (P1-2): `CheckDisconnectRecovery` (`thread/read`) on a `ReadOnlyReview` thread
    //    routes strictly to the Review client and NEVER invokes Standard client!
    {
        let dir = temp_p3_dir("r1-p1-2-rev-read");
        let ws_dir = dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let db_path = dir.join("workbench.db");

        let std_spawned = Arc::new(AtomicUsize::new(0));
        let rev_read_called = Arc::new(AtomicBool::new(false));

        let (r1_c2s_r, r1_c2s_w) = std::io::pipe().unwrap();
        let (r1_s2c_r, mut r1_s2c_w) = std::io::pipe().unwrap();
        let _rev_srv_1 = std::thread::spawn(move || {
            let mut br = BufReader::new(r1_c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                if method.is_empty() && id == Some(json!("sync-perm-1")) {
                    break;
                }
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            r1_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev-1", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            r1_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [] } })
                        );
                    }
                    "thread/start" => {
                        let _ = writeln!(
                            r1_s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "thread": { "id": "rev-rec-1" },
                                    "sandbox": { "type": "readOnly" },
                                    "approvalPolicy": "never"
                                }
                            })
                        );
                    }
                    "turn/start" => {
                        let _ = writeln!(
                            r1_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "turn": { "id": "rev-rec-t1" } } })
                        );
                        let _ = writeln!(
                            r1_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "method": "turn/started", "params": { "threadId": "rev-rec-1", "turn": { "id": "rev-rec-t1" } } })
                        );
                        let _ = writeln!(
                            r1_s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": "sync-perm-1",
                                "method": "item/permissions/requestApproval",
                                "params": { "threadId": "rev-rec-1", "turnId": "rev-rec-t1", "itemId": "p1", "permissions": {} }
                            })
                        );
                    }
                    _ => {}
                }
                let _ = r1_s2c_w.flush();
                line.clear();
            }
            drop(r1_s2c_w);
        });

        let rev_read_flag = Arc::clone(&rev_read_called);
        let (r2_c2s_r, r2_c2s_w) = std::io::pipe().unwrap();
        let (r2_s2c_r, mut r2_s2c_w) = std::io::pipe().unwrap();
        let _rev_srv_2 = std::thread::spawn(move || {
            let mut br = BufReader::new(r2_c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            r2_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev-2", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            r2_s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [] } })
                        );
                    }
                    "thread/read" => {
                        rev_read_flag.store(true, Ordering::SeqCst);
                        let _ = writeln!(
                            r2_s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "thread": {
                                        "id": "rev-rec-1",
                                        "turns": [{
                                            "id": "rev-rec-t1",
                                            "status": "completed",
                                            "durationMs": 40,
                                            "items": [
                                                { "id": "u-rr1", "type": "userMessage", "content": [{ "type": "text", "text": "check review recovery" }] },
                                                { "id": "a-rr1", "type": "agentMessage", "text": "review recovery ok" }
                                            ]
                                        }]
                                    }
                                }
                            })
                        );
                    }
                    _ => {}
                }
                let _ = r2_s2c_w.flush();
                line.clear();
            }
        });

        let (ws_id, rev_tid): (String, String);
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let proj = db
                .open_or_create_project(&ws_dir.to_string_lossy(), now)
                .unwrap();
            ws_id = proj.id.clone();
            let t_rev = db
                .create_thread(&proj.id, "Rev Recovery", HarnessKind::Codex, None, None, None, now)
                .unwrap();
            db.set_thread_capability_profile(&t_rev.id, CapabilityProfile::ReadOnlyReview, now)
                .unwrap();
            db.update_thread_permission_mode(&t_rev.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
                .unwrap();
            rev_tid = t_rev.id;
        }

        let std_cnt = Arc::clone(&std_spawned);
        let rev_queue = Arc::new(Mutex::new(VecDeque::from([
            (r1_s2c_r, r1_c2s_w),
            (r2_s2c_r, r2_c2s_w),
        ])));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            Some(Arc::new(move || {
                std_cnt.fetch_add(1, Ordering::SeqCst);
                Err(crate::harness::HarnessError::new(
                    "Standard client MUST NOT be spawned for ReadOnlyReview recovery",
                ))
            })),
            Some(Arc::new(move || {
                let (r, w) = rev_queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("review client slot");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id,
                thread_id: Some(rev_tid.clone()),
                content: "check review recovery".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl1 = Instant::now() + Duration::from_secs(6);
        let mut saw_disc = false;
        while Instant::now() < dl1 {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::DisconnectCheckPending { ref thread_id, .. } if thread_id == &rev_tid
            ) {
                saw_disc = true;
                break;
            }
        }
        assert!(saw_disc, "Review disconnect must emit DisconnectCheckPending");

        handle
            .try_send(UiCommand::CheckDisconnectRecovery {
                thread_id: rev_tid.clone(),
            })
            .unwrap();
        let dl2 = Instant::now() + Duration::from_secs(6);
        let mut recovered = false;
        while Instant::now() < dl2 {
            if matches!(
                wait_event(&handle, &mut guard).event,
                CoreEvent::ThreadStateUpdated {
                    ref thread_id,
                    state: ThreadRunState::Completed,
                    ..
                } if thread_id == &rev_tid
            ) {
                recovered = true;
                break;
            }
        }
        assert!(recovered, "P1-2: CheckDisconnectRecovery must reconcile review turn via Review client");
        assert!(rev_read_called.load(Ordering::SeqCst));
        assert_eq!(
            std_spawned.load(Ordering::SeqCst),
            0,
            "P1-2: ReadOnlyReview thread/read must NEVER spawn Standard client"
        );
        handle.shutdown_sync();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // 3. Subtest C (P1-4): Explicit `turn/start` rejection on a `ReadOnlyReview` thread immediately
    //    finalizes its pending `delegation_verifications` row to `unchecked`.
    {
        let dir = temp_p3_dir("r1-p1-4-turn-reject");
        let ws_dir = dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let db_path = dir.join("workbench.db");

        let (c2s_r, c2s_w) = std::io::pipe().unwrap();
        let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
        let _rev_srv = std::thread::spawn(move || {
            let mut br = BufReader::new(c2s_r);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap_or_default();
                let id = msg.get("id").cloned();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "codex-rev-rej", "version": "0.177.0" } } })
                        );
                    }
                    "mcpServerStatus/list" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({ "jsonrpc": "2.0", "id": id, "result": { "data": [] } })
                        );
                    }
                    "thread/start" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "thread": { "id": "rev-rej-native-1" },
                                    "sandbox": { "type": "readOnly" },
                                    "approvalPolicy": "never"
                                }
                            })
                        );
                    }
                    "turn/start" => {
                        let _ = writeln!(
                            s2c_w,
                            "{}",
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32602, "message": "model unavailable for review" }
                            })
                        );
                    }
                    _ => {}
                }
                let _ = s2c_w.flush();
                line.clear();
            }
        });

        let (ws_id, rev_tid, verification_id): (String, String, String);
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let now = unix_epoch_ms();
            let proj = db
                .open_or_create_project(&ws_dir.to_string_lossy(), now)
                .unwrap();
            ws_id = proj.id.clone();
            let exec_thr = db
                .create_thread(&proj.id, "Exec", HarnessKind::Codex, None, None, None, now)
                .unwrap();
            let rev_thr = db
                .create_thread(&proj.id, "Review Rej", HarnessKind::Codex, None, None, None, now)
                .unwrap();
            db.set_thread_capability_profile(&rev_thr.id, CapabilityProfile::ReadOnlyReview, now)
                .unwrap();
            db.update_thread_permission_mode(&rev_thr.id, Some(CODEX_MODE_READ_ONLY_STRICT), now)
                .unwrap();
            let exec_del = register_delegation(
                &mut db,
                &RegisterDelegationRequest {
                    caller_principal: format!("codex:{}", exec_thr.id),
                    request_id: "req-r1-p1-4-exec".into(),
                    payload_hash: "h-exec".into(),
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: proj.id.clone(),
                    harness: HarnessKind::Codex,
                    worktree_branch: None,
                    worktree_base_ref: None,
                },
                now,
            )
            .unwrap()
            .record()
            .clone();
            let rev_del = register_delegation(
                &mut db,
                &RegisterDelegationRequest {
                    caller_principal: format!("codex:{}", rev_thr.id),
                    request_id: "req-r1-p1-4-rev".into(),
                    payload_hash: "h-rev".into(),
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: proj.id.clone(),
                    harness: HarnessKind::Codex,
                    worktree_branch: None,
                    worktree_base_ref: None,
                },
                now + 1,
            )
            .unwrap()
            .record()
            .clone();
            set_delegation_read_only_enforced(&mut db, &rev_del.id, true, None, now + 1).unwrap();
            let v = db
                .create_delegation_verification_baseline(
                    &CreateVerificationBaselineParams {
                        execution_delegation_id: exec_del.id,
                        execution_thread_id: exec_thr.id,
                        execution_cwd: ws_dir.to_string_lossy().into_owned(),
                        execution_worktree_branch: None,
                        execution_result_cursor_seq: 1,
                        execution_result_item_id: "item-1".into(),
                        execution_result_sha256: "sha-1".into(),
                        execution_turn_ref: None,
                        requirements_revision: 0,
                        brief_id: None,
                        brief_digest: None,
                        workspace_content_fingerprint: "fp-1".into(),
                        actual_execution_model: None,
                        require_distinct_model: false,
                    },
                    now + 2,
                )
                .unwrap();
            db.bind_verification_review_delegation(
                &v.verification_id,
                &rev_del.id,
                &rev_thr.id,
                None,
                now + 3,
            )
            .unwrap();
            rev_tid = rev_thr.id;
            verification_id = v.verification_id;
        }

        let rev_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(Arc::new(move || {
                let (r, w) = rev_slot.lock().unwrap().take().expect("rev client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();

        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id,
                thread_id: Some(rev_tid),
                content: "run review".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl = Instant::now() + Duration::from_secs(5);
        let mut saw_err = false;
        while Instant::now() < dl {
            if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                && operation == "CodexSubmitPrompt"
                && message.contains("model unavailable for review")
            {
                saw_err = true;
                break;
            }
        }
        assert!(saw_err, "turn/start rejection must emit CodexSubmitPrompt error");
        handle.shutdown_sync();

        let db_check = WorkbenchDb::open(&db_path).unwrap();
        let finalized = db_check
            .get_delegation_verification(&verification_id)
            .unwrap()
            .expect("verification row exists");
        assert_eq!(
            finalized.verdict_status, "unchecked",
            "P1-4: explicit turn/start rejection must finalize pending verification to unchecked"
        );
        assert!(
            finalized.verdict_finalized_at_ms.is_some(),
            "P1-4: finalized timestamp must be stamped so verification is never stranded pending"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// GPT R-1 P1-08, P1-09, P1-10 production-call-chain regressions:
/// - P1-08: cross-project review ownership 403, non-execute route 400, omitted workspace inherits
///   execution project, conflicting workspace 400, and pre-dispatch `cwd != execution_cwd` hard block;
/// - P1-09: `try_codex_role_for_thread` fail-closed on missing/unreadable thread, atomic review
///   thread creation + verification binding rollback on error, atomic fork `readonly_review` lock;
/// - P1-10: active cancel (`StopTurn`) and `finalize_local_preflight_failure` both irreversibly
///   finalize pending verification as `unchecked`.
#[test]
fn wo160_gpt_r1_p1_08_09_10_cross_project_review_atomic_isolation_and_cancel_unchecked() {
    // --- P1-08 (tool layer): cross-project review authorization, route check, workspace inheritance ---
    {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let now = 1_700_000_000_000i64;
        db.set_global_delegation_routes(
            &GlobalDelegationRoutes {
                review_mode: DelegationReviewMode::IndependentReadOnly,
                review: DelegationRouteSpec {
                    harness: Some(HarnessKind::Codex),
                    model_id: Some("gpt-5.4".into()),
                    thinking_level: None,
                },
                ..Default::default()
            },
            now,
        )
        .unwrap();
        let ws_a = db.open_or_create_project("C:/tmp/wo160-p1-08-a", now).unwrap();
        let ws_b = db.open_or_create_project("C:/tmp/wo160-p1-08-b", now + 1).unwrap();
        let parent_a = db
            .create_thread(&ws_a.id, "parent-a", HarnessKind::Codex, None, None, None, now + 2)
            .unwrap();
        let other_a = db
            .create_thread(&ws_a.id, "other-a", HarnessKind::Codex, None, None, None, now + 2)
            .unwrap();
        let exec_child_b = db
            .create_thread(&ws_b.id, "exec-b", HarnessKind::Codex, None, None, None, now + 3)
            .unwrap();

        let owner_caller =
            VerifiedToolCaller::for_codex(&parent_a.id, "nt-parent-a", &ws_a.id);
        let stranger_caller =
            VerifiedToolCaller::for_codex(&other_a.id, "nt-other-a", &ws_a.id);

        // Start & settle an Execute delegation in Project B owned by `owner_caller` (in Project A).
        let exec_resp = execute_dynamic_tool_call(
            &mut db,
            &owner_caller,
            "delegate_start",
            &json!({
                "request_id": "req-p1-08-exec-b",
                "workspace_id": ws_b.id,
                "prompt": "build project B",
                "harness": "codex"
            }),
            now + 10,
        );
        assert!(exec_resp.success);
        let exec_del_id = parse_tool_body(&exec_resp)["delegation"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        mark_dispatching(&mut db, &exec_del_id, Some(&exec_child_b.id), now + 11).unwrap();
        mark_accepted(
            &mut db,
            &exec_del_id,
            Some(&exec_child_b.id),
            &NativeAcceptanceEvidence::Codex {
                native_thread_id: "nt-b".into(),
                turn_id: "t-b".into(),
                connection_generation: Some(1),
            },
            now + 12,
        )
        .unwrap();
        mark_terminal_with_settled_result(
            &mut db,
            &exec_del_id,
            DelegationPhase::Succeeded,
            Some(1),
            Some("item-b"),
            Some("sha-b"),
            Some("t-b"),
            Some("gpt-5.4"),
            None,
            now + 13,
        )
        .unwrap();

        // 1. Unrelated caller MUST be rejected with 403 forbidden!
        let r_forbid = execute_dynamic_tool_call(
            &mut db,
            &stranger_caller,
            "delegate_start",
            &json!({
                "request_id": "req-p1-08-stranger",
                "route": "review",
                "execution_delegation_id": exec_del_id,
                "prompt": "steal review"
            }),
            now + 14,
        );
        assert!(!r_forbid.success);
        assert_eq!(parse_tool_body(&r_forbid)["status_code"], 403);
        assert_eq!(parse_tool_body(&r_forbid)["error"], "forbidden");

        // 2. Explicit conflicting workspace_id (Project A != Project B) MUST be rejected 400!
        let r_mismatch = execute_dynamic_tool_call(
            &mut db,
            &owner_caller,
            "delegate_start",
            &json!({
                "request_id": "req-p1-08-mismatch",
                "route": "review",
                "execution_delegation_id": exec_del_id,
                "workspace_id": ws_a.id,
                "prompt": "wrong workspace review"
            }),
            now + 15,
        );
        assert!(!r_mismatch.success);
        assert_eq!(parse_tool_body(&r_mismatch)["status_code"], 400);
        assert_eq!(parse_tool_body(&r_mismatch)["error"], "review_workspace_mismatch");

        // 3. Omitting `workspace_id` MUST automatically inherit `exec_del.workspace_id` (Project B)!
        let r_inherit = execute_dynamic_tool_call(
            &mut db,
            &owner_caller,
            "delegate_start",
            &json!({
                "request_id": "req-p1-08-inherit",
                "route": "review",
                "execution_delegation_id": exec_del_id,
                "prompt": "review project B"
            }),
            now + 16,
        );
        assert!(r_inherit.success, "omitted workspace_id review must succeed");
        let inherit_body = parse_tool_body(&r_inherit);
        assert_eq!(
            inherit_body["delegation"]["workspace_id"].as_str(),
            Some(ws_b.id.as_str()),
            "P1-08: review delegation omitting workspace_id must inherit execution workspace_id"
        );
        let rev_del_id = inherit_body["delegation"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 4. Targeting a non-execute (Review) delegation as `execution_delegation_id` MUST fail 400!
        let r_bad_route = execute_dynamic_tool_call(
            &mut db,
            &owner_caller,
            "delegate_start",
            &json!({
                "request_id": "req-p1-08-bad-route",
                "route": "review",
                "execution_delegation_id": rev_del_id,
                "prompt": "review a review"
            }),
            now + 17,
        );
        assert!(!r_bad_route.success);
        assert_eq!(parse_tool_body(&r_bad_route)["status_code"], 400);
        assert_eq!(
            parse_tool_body(&r_bad_route)["error"],
            "invalid_execution_delegation_route"
        );
    }

    // --- P1-09: Atomic review child thread creation & atomic fork role lock + fail-closed role ---
    {
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let now = 1_700_000_000_000i64;
        let ws = db.open_or_create_project("C:/tmp/wo160-p1-09", now).unwrap();
        let exec_thr = db
            .create_thread(&ws.id, "exec", HarnessKind::Codex, None, None, None, now + 1)
            .unwrap();
        let exec_del = register_delegation(
            &mut db,
            &RegisterDelegationRequest {
                caller_principal: "codex:p".into(),
                request_id: "req-p1-09-exec".into(),
                payload_hash: "h-1".into(),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: ws.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 1,
        )
        .unwrap()
        .record()
        .clone();
        let ver = db
            .create_delegation_verification_baseline(
                &CreateVerificationBaselineParams {
                    execution_delegation_id: exec_del.id,
                    execution_thread_id: exec_thr.id.clone(),
                    execution_cwd: "C:/tmp/wo160-p1-09".into(),
                    execution_worktree_branch: None,
                    execution_result_cursor_seq: 1,
                    execution_result_item_id: "i-1".into(),
                    execution_result_sha256: "s-1".into(),
                    execution_turn_ref: None,
                    requirements_revision: 0,
                    brief_id: None,
                    brief_digest: None,
                    workspace_content_fingerprint: "fp".into(),
                    actual_execution_model: None,
                    require_distinct_model: false,
                },
                now + 2,
            )
            .unwrap();

        // Failing verification bind MUST roll back the entire review child thread creation!
        let threads_before = db.list_threads_for_workspace(&ws.id).unwrap().len();
        let origin = SubmitOrigin::Delegation {
            request_id: "del-rev-fail".into(),
            parent_thread_id: "parent-x".into(),
        };
        let atomic_err = db.create_readonly_review_child_thread_atomic(
            &ws.id,
            "verify work",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            &origin,
            None,
            Some("ver-nonexistent"),
            "del-rev-fail",
            None,
            now + 3,
        );
        assert!(
            atomic_err.is_err(),
            "P1-09: missing verification_id must abort & roll back atomic review thread creation"
        );
        assert_eq!(
            db.list_threads_for_workspace(&ws.id).unwrap().len(),
            threads_before,
            "P1-09: rolled-back atomic review creation must leave ZERO exposed threads"
        );

        // Valid verification bind succeeds atomically with `readonly_review` + strict mode + binding!
        let rev_del_ok = register_delegation(
            &mut db,
            &RegisterDelegationRequest {
                caller_principal: "codex:p".into(),
                request_id: "req-p1-09-rev-ok".into(),
                payload_hash: "h-rev-ok".into(),
                parent_thread_id: None,
                target_host_id: None,
                workspace_id: ws.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            now + 4,
        )
        .unwrap()
        .record()
        .clone();
        let origin_ok = SubmitOrigin::Delegation {
            request_id: rev_del_ok.id.clone(),
            parent_thread_id: exec_thr.id.clone(),
        };
        let (rev_thr, _, _) = db
            .create_readonly_review_child_thread_atomic(
                &ws.id,
                "verify work",
                HarnessKind::Codex,
                Some("gpt-5.4"),
                None,
                &origin_ok,
                None,
                Some(&ver.verification_id),
                &rev_del_ok.id,
                None,
                now + 5,
            )
            .unwrap();
        assert_eq!(
            db.get_thread_capability_profile(&rev_thr.id).unwrap(),
            Some(CapabilityProfile::ReadOnlyReview)
        );
        assert_eq!(
            rev_thr.permission_mode.as_deref(),
            Some(CODEX_MODE_READ_ONLY_STRICT)
        );
        let ver_after = db
            .get_delegation_verification(&ver.verification_id)
            .unwrap()
            .unwrap();
        assert_eq!(ver_after.review_thread_id.as_deref(), Some(rev_thr.id.as_str()));

        // Atomic fork inherits `readonly_review` + strict permission mode in one tx!
        let forked = db
            .create_forked_thread_atomic(
                &rev_thr,
                &crate::model::ThreadForkInfo {
                    forked_from_thread_id: Some(rev_thr.id.clone()),
                    forked_from_item_seq: Some(1),
                    forked_from_title: rev_thr.title.clone(),
                    fork_mode: crate::model::ForkMode::ExcerptFallback,
                    fallback_reason: None,
                },
                None,
                None,
                None,
                Some("excerpt"),
                1,
                false,
                now + 6,
            )
            .unwrap();
        assert_eq!(
            db.get_thread_capability_profile(&forked.id).unwrap(),
            Some(CapabilityProfile::ReadOnlyReview),
            "P1-09: forked thread from readonly_review MUST atomically lock readonly_review"
        );
        assert_eq!(
            forked.permission_mode.as_deref(),
            Some(CODEX_MODE_READ_ONLY_STRICT)
        );

        // Forking from a missing source thread rolls back completely (zero threads created)!
        let count_before_bad_fork = db.list_threads_for_workspace(&ws.id).unwrap().len();
        let mut phantom_source = rev_thr.clone();
        phantom_source.id = "thr-does-not-exist".into();
        let bad_fork = db.create_forked_thread_atomic(
            &phantom_source,
            &crate::model::ThreadForkInfo {
                forked_from_thread_id: Some(phantom_source.id.clone()),
                forked_from_item_seq: Some(1),
                forked_from_title: "phantom".into(),
                fork_mode: crate::model::ForkMode::ExcerptFallback,
                fallback_reason: None,
            },
            None,
            None,
            None,
            None,
            1,
            false,
            now + 7,
        );
        assert!(bad_fork.is_err(), "P1-09: missing source profile must fail fork atomically");
        assert_eq!(
            db.list_threads_for_workspace(&ws.id).unwrap().len(),
            count_before_bad_fork
        );

        // `try_codex_role_for_thread` MUST fail closed on missing thread!
        let (worker, _, _) = super::agy::agy_worker_with_active_turn();
        assert!(
            worker.try_codex_role_for_thread("thr-missing-profile").is_err(),
            "P1-09: try_codex_role_for_thread must fail closed when thread profile cannot be read"
        );
    }

    // --- P1-08 (pre-dispatch cwd == execution_cwd) & P1-10 (StopTurn & preflight unchecked) ---
    {
        let dir = temp_p3_dir("p1-08-10-cwd-and-cancel");
        let ws_a_dir = dir.join("ws-a");
        let ws_b_dir = dir.join("ws-b");
        std::fs::create_dir_all(&ws_a_dir).unwrap();
        std::fs::create_dir_all(&ws_b_dir).unwrap();
        let db_path = dir.join("workbench.db");
        let now = 1_700_000_000_000i64;

        let ws_a_id: String;
        let rev_mismatch_tid: String;
        let ver_mismatch_id: String;
        let rev_cancel_tid: String;
        let ver_cancel_id: String;
        {
            let mut db = WorkbenchDb::open(&db_path).unwrap();
            let ws_a = db
                .open_or_create_project(&ws_a_dir.to_string_lossy(), now)
                .unwrap();
            ws_a_id = ws_a.id.clone();
            let exec_thr = db
                .create_thread(&ws_a.id, "exec", HarnessKind::Codex, None, None, None, now + 1)
                .unwrap();
            let exec_del = register_delegation(
                &mut db,
                &RegisterDelegationRequest {
                    caller_principal: "codex:p".into(),
                    request_id: "req-p1-08-10-exec".into(),
                    payload_hash: "h-e".into(),
                    parent_thread_id: None,
                    target_host_id: None,
                    workspace_id: ws_a.id.clone(),
                    harness: HarnessKind::Codex,
                    worktree_branch: None,
                    worktree_base_ref: None,
                },
                now + 1,
            )
            .unwrap()
            .record()
            .clone();

            // Verification 1: `execution_cwd` points to `ws_b_dir` while review thread runs in `ws_a_dir`!
            let ver1 = db
                .create_delegation_verification_baseline(
                    &CreateVerificationBaselineParams {
                        execution_delegation_id: exec_del.id.clone(),
                        execution_thread_id: exec_thr.id.clone(),
                        execution_cwd: ws_b_dir.to_string_lossy().into_owned(),
                        execution_worktree_branch: None,
                        execution_result_cursor_seq: 1,
                        execution_result_item_id: "i-1".into(),
                        execution_result_sha256: "s-1".into(),
                        execution_turn_ref: None,
                        requirements_revision: 0,
                        brief_id: None,
                        brief_digest: None,
                        workspace_content_fingerprint: "fp1".into(),
                        actual_execution_model: None,
                        require_distinct_model: false,
                    },
                    now + 2,
                )
                .unwrap();
            let rev_del_mismatch = register_delegation(
                &mut db,
                &RegisterDelegationRequest {
                    caller_principal: "codex:p".into(),
                    request_id: "req-p1-08-10-rev-mismatch".into(),
                    payload_hash: "h-rev-mismatch".into(),
                    parent_thread_id: Some(exec_thr.id.clone()),
                    target_host_id: None,
                    workspace_id: ws_a.id.clone(),
                    harness: HarnessKind::Codex,
                    worktree_branch: None,
                    worktree_base_ref: None,
                },
                now + 2,
            )
            .unwrap()
            .record()
            .clone();
            let (rev1, _, _) = db
                .create_readonly_review_child_thread_atomic(
                    &ws_a.id,
                    "cwd mismatch review",
                    HarnessKind::Codex,
                    None,
                    None,
                    &SubmitOrigin::Delegation {
                        request_id: rev_del_mismatch.id.clone(),
                        parent_thread_id: exec_thr.id.clone(),
                    },
                    None,
                    Some(&ver1.verification_id),
                    &rev_del_mismatch.id,
                    None,
                    now + 3,
                )
                .unwrap();
            rev_mismatch_tid = rev1.id;
            ver_mismatch_id = ver1.verification_id;

            // Verification 2: active cancel (`StopTurn`) before `CodexThreadPrepared` finishes!
            let ver2 = db
                .create_delegation_verification_baseline(
                    &CreateVerificationBaselineParams {
                        execution_delegation_id: exec_del.id,
                        execution_thread_id: exec_thr.id.clone(),
                        execution_cwd: ws_a_dir.to_string_lossy().into_owned(),
                        execution_worktree_branch: None,
                        execution_result_cursor_seq: 1,
                        execution_result_item_id: "i-1".into(),
                        execution_result_sha256: "s-1".into(),
                        execution_turn_ref: None,
                        requirements_revision: 0,
                        brief_id: None,
                        brief_digest: None,
                        workspace_content_fingerprint: "fp2".into(),
                        actual_execution_model: None,
                        require_distinct_model: false,
                    },
                    now + 4,
                )
                .unwrap();
            let rev_del_cancel = register_delegation(
                &mut db,
                &RegisterDelegationRequest {
                    caller_principal: "codex:p".into(),
                    request_id: "req-p1-08-10-rev-cancel".into(),
                    payload_hash: "h-rev-cancel".into(),
                    parent_thread_id: Some(exec_thr.id.clone()),
                    target_host_id: None,
                    workspace_id: ws_a.id.clone(),
                    harness: HarnessKind::Codex,
                    worktree_branch: None,
                    worktree_base_ref: None,
                },
                now + 4,
            )
            .unwrap()
            .record()
            .clone();
            let (rev2, _, _) = db
                .create_readonly_review_child_thread_atomic(
                    &ws_a.id,
                    "cancel me review",
                    HarnessKind::Codex,
                    None,
                    None,
                    &SubmitOrigin::Delegation {
                        request_id: rev_del_cancel.id.clone(),
                        parent_thread_id: exec_thr.id,
                    },
                    None,
                    Some(&ver2.verification_id),
                    &rev_del_cancel.id,
                    None,
                    now + 5,
                )
                .unwrap();
            rev_cancel_tid = rev2.id;
            ver_cancel_id = ver2.verification_id;
        }

        // Mock review Codex server tracking whether ANY `thread/start` or `turn/start` was sent
        // and holding `thread/start` briefly during Test 2 so `StopTurn` lands strictly BEFORE
        // `CodexThreadPrepared` completes!
        let (c2s_r, c2s_w) = std::io::pipe().unwrap();
        let (s2c_r, mut s2c_w) = std::io::pipe().unwrap();
        let saw_dispatch_rpc = Arc::new(AtomicBool::new(false));
        let saw_dispatch_rpc_srv = Arc::clone(&saw_dispatch_rpc);
        let release_thread_start = Arc::new(AtomicBool::new(false));
        let release_thread_start_srv = Arc::clone(&release_thread_start);
        let srv_handle = std::thread::spawn(move || {
            let mut reader = BufReader::new(c2s_r);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let msg: Value = serde_json::from_str(trimmed).unwrap();
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "thread/start" || method == "turn/start" {
                    saw_dispatch_rpc_srv.store(true, Ordering::SeqCst);
                }
                if let Some(id_val) = msg.get("id").cloned() {
                    if method == "thread/start" {
                        let hold_dl = Instant::now() + Duration::from_secs(2);
                        while !release_thread_start_srv.load(Ordering::SeqCst)
                            && Instant::now() < hold_dl
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id_val,
                            "error": { "code": -32000, "message": "aborted by test" }
                        });
                        let _ = writeln!(s2c_w, "{resp}");
                        let _ = s2c_w.flush();
                    } else {
                        let result = match method {
                            "initialize" => json!({}),
                            "mcpServerStatus/list" => json!({ "data": [] }),
                            _ => json!({}),
                        };
                        let resp = json!({"jsonrpc": "2.0", "id": id_val, "result": result});
                        let _ = writeln!(s2c_w, "{resp}");
                        let _ = s2c_w.flush();
                    }
                }
                line.clear();
            }
        });

        let rev_slot = Arc::new(Mutex::new(Some((s2c_r, c2s_w))));
        let handle = CoreRuntime::spawn_file_with_codex_and_review_factories(
            db_path.clone(),
            CoreRuntimeConfig::default(),
            None,
            Some(Arc::new(move || {
                let (r, w) = rev_slot.lock().unwrap().take().expect("rev client once");
                Ok(CodexClient::from_io(r, w, None))
            })),
        );
        let mut guard = EventSeqGuard::new();

        // 1. P1-08 + P1-10: Dispatching `rev_mismatch_tid` (cwd != execution_cwd) fails closed
        //    BEFORE sending any `thread/start`/`turn/start` AND finalizes verification `unchecked`!
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_a_id.clone(),
                thread_id: Some(rev_mismatch_tid),
                content: "run review".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl1 = Instant::now() + Duration::from_secs(5);
        let mut saw_cwd_err = false;
        while Instant::now() < dl1 {
            if let CoreEvent::Error { operation, message } = wait_event(&handle, &mut guard).event
                && operation == "CodexSubmitPrompt"
                && message.contains("review_cwd_mismatch")
            {
                saw_cwd_err = true;
                break;
            }
        }
        assert!(saw_cwd_err, "P1-08: mismatched cwd must emit review_cwd_mismatch error");
        assert!(
            !saw_dispatch_rpc.load(Ordering::SeqCst),
            "P1-08: mismatched cwd MUST block BEFORE thread/start or turn/start"
        );

        // 2. P1-10: Submit `rev_cancel_tid` so it enters `Running` with `pending_turn_launches`
        //    in flight (BEFORE `CodexThreadPrepared` completes!), then send `UiCommand::StopTurn`
        //    and verify `TurnStopped` immediately settles `ver_cancel_id` to `unchecked`!
        handle
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_a_id,
                thread_id: Some(rev_cancel_tid.clone()),
                content: "start review then cancel".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let dl_sub = Instant::now() + Duration::from_secs(5);
        let mut saw_cancel_submitted = false;
        while Instant::now() < dl_sub {
            if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&handle, &mut guard).event
                && thread.id == rev_cancel_tid
            {
                saw_cancel_submitted = true;
                break;
            }
        }
        assert!(saw_cancel_submitted, "P1-10: rev_cancel_tid must enter Running via SubmitPrompt");

        handle
            .try_send(UiCommand::StopTurn {
                thread_id: rev_cancel_tid.clone(),
            })
            .unwrap();
        let dl2 = Instant::now() + Duration::from_secs(5);
        let mut saw_cancel_settled = false;
        while Instant::now() < dl2 {
            match wait_event(&handle, &mut guard).event {
                CoreEvent::TurnStopped { updated_thread, .. }
                    if updated_thread.id == rev_cancel_tid =>
                {
                    saw_cancel_settled = true;
                    break;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: ThreadRunState::Idle,
                    ..
                } if thread_id == rev_cancel_tid => {
                    saw_cancel_settled = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_cancel_settled, "P1-10: StopTurn must settle review thread");
        // Verify `ver_cancel_id` was already finalized by `StopTurn` BEFORE releasing `thread/start`!
        {
            let db_mid = WorkbenchDb::open(&db_path).unwrap();
            let v2_mid = db_mid
                .get_delegation_verification(&ver_cancel_id)
                .unwrap()
                .unwrap();
            assert_eq!(
                v2_mid.verdict_status, "unchecked",
                "P1-10: StopTurn must finalize pending verification to unchecked BEFORE CodexThreadPrepared returns"
            );
        }
        release_thread_start.store(true, Ordering::SeqCst);
        handle.shutdown_sync();
        let _ = srv_handle.join();

        let db_check = WorkbenchDb::open(&db_path).unwrap();
        let v1 = db_check
            .get_delegation_verification(&ver_mismatch_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            v1.verdict_status, "unchecked",
            "P1-10: finalize_local_preflight_failure must finalize pending verification to unchecked"
        );
        let v2 = db_check
            .get_delegation_verification(&ver_cancel_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            v2.verdict_status, "unchecked",
            "P1-10: StopTurn active cancellation must finalize pending verification to unchecked"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// GPT R-2 P1-01: `create_readonly_review_child_thread_atomic` with `Some(brief_id)` uses
/// `bound_delegation_id` (not non-existent `delegation_id`), succeeds for unbound or same-bound
/// briefs, and rejects + rolls back when the brief is bound to a different delegation or revoked.
#[test]
fn wo160_gpt_r2_p1_01_atomic_review_thread_with_brief_binding() {
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now = 1_700_000_000_000i64;
    let ws = db
        .open_or_create_project("C:/tmp/wo160-r2-p1-01", now)
        .unwrap();
    let parent_thr = db
        .create_thread(&ws.id, "parent", HarnessKind::Codex, None, None, None, now)
        .unwrap();
    let exec_thr = db
        .create_thread(
            &ws.id,
            "exec",
            HarnessKind::Codex,
            None,
            None,
            None,
            now + 1,
        )
        .unwrap();

    let mk_review_pair = |db: &mut WorkbenchDb, tag: &str, ts: i64| {
        let exec_del = register_delegation(
            db,
            &RegisterDelegationRequest {
                caller_principal: format!("codex:{}", parent_thr.id),
                request_id: format!("req-r2-p1-01-exec-{tag}"),
                payload_hash: format!("h-exec-{tag}"),
                parent_thread_id: Some(parent_thr.id.clone()),
                target_host_id: None,
                workspace_id: ws.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            ts,
        )
        .unwrap()
        .record()
        .clone();
        let rev_del = register_delegation(
            db,
            &RegisterDelegationRequest {
                caller_principal: format!("codex:{}", parent_thr.id),
                request_id: format!("req-r2-p1-01-rev-{tag}"),
                payload_hash: format!("h-rev-{tag}"),
                parent_thread_id: Some(parent_thr.id.clone()),
                target_host_id: None,
                workspace_id: ws.id.clone(),
                harness: HarnessKind::Codex,
                worktree_branch: None,
                worktree_base_ref: None,
            },
            ts + 1,
        )
        .unwrap()
        .record()
        .clone();
        let ver = db
            .create_delegation_verification_baseline(
                &CreateVerificationBaselineParams {
                    execution_delegation_id: exec_del.id,
                    execution_thread_id: exec_thr.id.clone(),
                    execution_cwd: "C:/tmp/wo160-r2-p1-01".into(),
                    execution_worktree_branch: None,
                    execution_result_cursor_seq: 1,
                    execution_result_item_id: format!("item-{tag}"),
                    execution_result_sha256: format!("sha-{tag}"),
                    execution_turn_ref: None,
                    requirements_revision: 0,
                    brief_id: None,
                    brief_digest: None,
                    workspace_content_fingerprint: format!("fp-{tag}"),
                    actual_execution_model: None,
                    require_distinct_model: false,
                },
                ts + 2,
            )
            .unwrap();
        (rev_del, ver)
    };

    // Case 1: Unbound brief passed as `Some(brief_id)` binds atomically via `bound_delegation_id`.
    let (rev_del_a, ver_a) = mk_review_pair(&mut db, "a", now + 10);
    let brief_a = db
        .create_delegation_brief(
            &ws.id,
            Some(&parent_thr.id),
            "review",
            "R2-P1-01 验收简报 A",
            "核对只读验收绑定 SQL 字段",
            &["必须写入 bound_delegation_id".into()],
            now + 15,
        )
        .unwrap();
    let origin_a = SubmitOrigin::Delegation {
        request_id: rev_del_a.id.clone(),
        parent_thread_id: parent_thr.id.clone(),
    };
    let (rev_thr_a, _, created_a) = db
        .create_readonly_review_child_thread_atomic(
            &ws.id,
            "verify brief a",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            &origin_a,
            None,
            Some(&ver_a.verification_id),
            &rev_del_a.id,
            Some(&brief_a.brief_id),
            now + 16,
        )
        .expect("R2-P1-01: atomic review creation with Some(brief_id) MUST succeed");
    assert!(created_a);
    assert_eq!(
        db.get_thread_capability_profile(&rev_thr_a.id).unwrap(),
        Some(CapabilityProfile::ReadOnlyReview)
    );
    assert_eq!(
        rev_thr_a.permission_mode.as_deref(),
        Some(CODEX_MODE_READ_ONLY_STRICT)
    );
    let brief_a_after = db
        .get_delegation_brief(&brief_a.brief_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        brief_a_after.bound_delegation_id.as_deref(),
        Some(rev_del_a.id.as_str()),
        "R2-P1-01: bound_delegation_id must match review delegation"
    );
    assert_eq!(
        brief_a_after.child_thread_id.as_deref(),
        Some(rev_thr_a.id.as_str()),
        "R2-P1-01: child_thread_id must match created review thread"
    );

    // Case 2: Reusing a brief already bound to a DIFFERENT delegation MUST fail & roll back!
    let (rev_del_b, ver_b) = mk_review_pair(&mut db, "b", now + 20);
    let threads_before_conflict = db.list_threads_for_workspace(&ws.id).unwrap().len();
    let origin_b = SubmitOrigin::Delegation {
        request_id: rev_del_b.id.clone(),
        parent_thread_id: parent_thr.id.clone(),
    };
    let conflict_err = db.create_readonly_review_child_thread_atomic(
        &ws.id,
        "verify brief conflict",
        HarnessKind::Codex,
        Some("gpt-5.4"),
        None,
        &origin_b,
        None,
        Some(&ver_b.verification_id),
        &rev_del_b.id,
        Some(&brief_a.brief_id),
        now + 26,
    );
    assert!(
        conflict_err.is_err(),
        "R2-P1-01: brief already bound to another delegation must be rejected"
    );
    assert_eq!(
        db.list_threads_for_workspace(&ws.id).unwrap().len(),
        threads_before_conflict,
        "R2-P1-01: conflicting brief must roll back review thread creation completely"
    );
    let brief_a_still = db
        .get_delegation_brief(&brief_a.brief_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        brief_a_still.bound_delegation_id.as_deref(),
        Some(rev_del_a.id.as_str())
    );
    assert_eq!(
        brief_a_still.child_thread_id.as_deref(),
        Some(rev_thr_a.id.as_str())
    );

    // Case 3: Pre-bound brief (from `authorize_and_bind_brief_for_delegation`) with matching
    // `bound_delegation_id == rev_del_c.id` succeeds atomically and binds `child_thread_id`!
    let (rev_del_c, ver_c) = mk_review_pair(&mut db, "c", now + 30);
    let brief_c = db
        .create_delegation_brief(
            &ws.id,
            Some(&parent_thr.id),
            "review",
            "R2-P1-01 预绑定简报 C",
            "验证与 session.rs 预绑定流程完全兼容",
            &["保持一致绑定".into()],
            now + 35,
        )
        .unwrap();
    db.authorize_and_bind_brief_for_delegation(
        &brief_c.brief_id,
        &ws.id,
        &parent_thr.id,
        Some(&rev_del_c.id),
        now + 36,
    )
    .unwrap();
    let origin_c = SubmitOrigin::Delegation {
        request_id: rev_del_c.id.clone(),
        parent_thread_id: parent_thr.id.clone(),
    };
    let (rev_thr_c, _, _) = db
        .create_readonly_review_child_thread_atomic(
            &ws.id,
            "verify brief c",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            &origin_c,
            None,
            Some(&ver_c.verification_id),
            &rev_del_c.id,
            Some(&brief_c.brief_id),
            now + 37,
        )
        .expect("R2-P1-01: pre-bound matching brief must succeed atomically");
    let brief_c_after = db
        .get_delegation_brief(&brief_c.brief_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        brief_c_after.bound_delegation_id.as_deref(),
        Some(rev_del_c.id.as_str())
    );
    assert_eq!(
        brief_c_after.child_thread_id.as_deref(),
        Some(rev_thr_c.id.as_str())
    );
}
