//! WO-175 regression unit & integration tests:
//! - Standalone `agy --print` CLI argument builders (`btw`, `prediction`, `watch`) appending
//!   `--add-dir <dir>` strictly for Gemini-family models when the rules directory exists
//! - End-to-end `CoreRuntime` Agy ACP `session/new`, `session/load`, `session/fork` passing
//!   model-family `additionalDirectories` without touching `systemPrompt` (1x billing preserved)
//! - Same-family model switch reusing native session vs cross-family switch resetting/creating a
//!   clean native session (both live & cold-resumed, via `UpdateThreadConfig` and `SubmitPrompt`)

use std::io::{BufRead, BufReader, Write};

use serde_json::{Value, json};

use super::super::*;
use super::wait_event;
use crate::harness::agy::{AGY_RULES_ENV_TEST_LOCK, P4D_AGY_GEMINI_RULES_DIR_ENV};

struct ScopedAgyRulesDirEnv {
    prev: Option<std::ffi::OsString>,
}

impl ScopedAgyRulesDirEnv {
    fn set(value: Option<&std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(P4D_AGY_GEMINI_RULES_DIR_ENV);
        // SAFETY: callers hold `AGY_RULES_ENV_TEST_LOCK` for the full scope.
        unsafe {
            match value {
                Some(v) => std::env::set_var(P4D_AGY_GEMINI_RULES_DIR_ENV, v),
                None => std::env::remove_var(P4D_AGY_GEMINI_RULES_DIR_ENV),
            }
        }
        Self { prev }
    }
}

impl Drop for ScopedAgyRulesDirEnv {
    fn drop(&mut self) {
        // SAFETY: callers hold `AGY_RULES_ENV_TEST_LOCK` for the full scope.
        unsafe {
            match self.prev.as_ref() {
                Some(v) => std::env::set_var(P4D_AGY_GEMINI_RULES_DIR_ENV, v),
                None => std::env::remove_var(P4D_AGY_GEMINI_RULES_DIR_ENV),
            }
        }
    }
}

fn temp_wo175_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "p4d-wo175-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create wo175 temp dir");
    dir
}

fn has_add_dir_pair(args: &[String], expected_dir: &str) -> bool {
    args.windows(2)
        .any(|w| w[0] == "--add-dir" && w[1] == expected_dir)
}

fn has_any_add_dir(args: &[String]) -> bool {
    args.iter().any(|a| a == "--add-dir")
}

#[test]
fn wo175_agy_print_cli_args_add_dir_for_gemini_only() {
    let root = temp_wo175_dir("print-args");
    let rules_dir = root.join("gemini-rules");
    let missing_dir = root.join("missing-rules");
    std::fs::create_dir_all(&rules_dir).expect("create rules dir");
    let rules_dir_str = rules_dir.to_string_lossy().into_owned();

    let codex_mode =
        CoreCodexMode::CustomLaunch(CodexLaunchConfig::for_binary(PathBuf::from("codex.exe")));
    let pi_mode = CorePiMode::CustomLaunch(PiLaunchConfig::for_binary(PathBuf::from("pi.exe")));
    let agy_mode =
        CoreAgyMode::CustomLaunch(AgyLaunchConfig::for_binary(PathBuf::from("agy.EXE")));

    let _env_lock = AGY_RULES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // 1. Rules directory exists: Gemini models get `--add-dir <dir>`; Claude / Other / None do NOT.
    {
        let _guard = ScopedAgyRulesDirEnv::set(Some(rules_dir.as_os_str()));

        for gemini_model in ["gemini-4-neon", "GEMINI-3-FLASH"] {
            let btw_spec = btw::resolve_btw_cli_spec(
                HarnessKind::Agy,
                Some(gemini_model),
                "explain snippet",
                &codex_mode,
                &pi_mode,
                &agy_mode,
            )
            .expect("btw agy gemini spec");
            assert!(
                has_add_dir_pair(&btw_spec.args, &rules_dir_str),
                "btw agy --print for {gemini_model} must include --add-dir {rules_dir_str}, got: {:?}",
                btw_spec.args
            );
            assert!(
                !btw_spec.args.iter().any(|a| a.contains("systemPrompt")),
                "btw args must not inject custom systemPrompt"
            );

            let pred_spec = prediction::resolve_prediction_cli_spec(
                HarnessKind::Agy,
                Some(gemini_model),
                "predict next",
                &codex_mode,
                &[],
                &pi_mode,
                &agy_mode,
            )
            .expect("prediction agy gemini spec");
            assert!(
                has_add_dir_pair(&pred_spec.args, &rules_dir_str),
                "prediction agy --print for {gemini_model} must include --add-dir {rules_dir_str}, got: {:?}",
                pred_spec.args
            );

            let watch_args = watch::build_watchdog_judge_agy_args(Some(gemini_model), "judge")
                .expect("watch agy gemini args");
            assert!(
                has_add_dir_pair(&watch_args, &rules_dir_str),
                "watch agy --print for {gemini_model} must include --add-dir {rules_dir_str}, got: {watch_args:?}"
            );
        }

        for non_gemini in [
            Some("claude-sonnet-4-5"),
            Some("anthropic/CLAUDE-OPUS-4-6"),
            Some("gpt-5.4"),
            None,
        ] {
            let btw_spec = btw::resolve_btw_cli_spec(
                HarnessKind::Agy,
                non_gemini,
                "explain snippet",
                &codex_mode,
                &pi_mode,
                &agy_mode,
            )
            .expect("btw agy non-gemini spec");
            assert!(
                !has_any_add_dir(&btw_spec.args),
                "btw agy --print for {non_gemini:?} must NOT pass --add-dir, got: {:?}",
                btw_spec.args
            );

            let pred_spec = prediction::resolve_prediction_cli_spec(
                HarnessKind::Agy,
                non_gemini,
                "predict next",
                &codex_mode,
                &[],
                &pi_mode,
                &agy_mode,
            )
            .expect("prediction agy non-gemini spec");
            assert!(
                !has_any_add_dir(&pred_spec.args),
                "prediction agy --print for {non_gemini:?} must NOT pass --add-dir, got: {:?}",
                pred_spec.args
            );

            let watch_args = watch::build_watchdog_judge_agy_args(non_gemini, "judge")
                .expect("watch agy non-gemini args");
            assert!(
                !has_any_add_dir(&watch_args),
                "watch agy --print for {non_gemini:?} must NOT pass --add-dir, got: {watch_args:?}"
            );
        }
    }

    // 2. Rules directory does NOT exist: even Gemini models must omit `--add-dir`.
    {
        let _guard = ScopedAgyRulesDirEnv::set(Some(missing_dir.as_os_str()));

        let btw_spec = btw::resolve_btw_cli_spec(
            HarnessKind::Agy,
            Some("gemini-4-neon"),
            "explain snippet",
            &codex_mode,
            &pi_mode,
            &agy_mode,
        )
        .expect("btw missing rules dir spec");
        assert!(!has_any_add_dir(&btw_spec.args));

        let pred_spec = prediction::resolve_prediction_cli_spec(
            HarnessKind::Agy,
            Some("gemini-4-neon"),
            "predict next",
            &codex_mode,
            &[],
            &pi_mode,
            &agy_mode,
        )
        .expect("prediction missing rules dir spec");
        assert!(!has_any_add_dir(&pred_spec.args));

        let watch_args = watch::build_watchdog_judge_agy_args(Some("gemini-4-neon"), "judge")
            .expect("watch missing rules dir args");
        assert!(!has_any_add_dir(&watch_args));
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[derive(Debug, Clone)]
struct RecordedAgyRpc {
    method: String,
    params: Value,
}

fn make_wo175_mock_agy_factory(
    recorded: Arc<Mutex<Vec<RecordedAgyRpc>>>,
    session_seq: Arc<AtomicU64>,
) -> AgyClientFactory {
    let msg_seq = Arc::new(AtomicU64::new(1));
    Arc::new(move |_req: &AgySessionLaunchRequest| {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
        let recorded_srv = Arc::clone(&recorded);
        let session_seq_srv = Arc::clone(&session_seq);
        let msg_seq_srv = Arc::clone(&msg_seq);

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut current_model = "gemini-4-neon".to_string();
            let mut current_thought = "high".to_string();
            let mut active_sid = String::new();

            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };

            let make_config_options = |model: &str, thought: &str| -> Value {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": model,
                        "options": [
                            { "value": "gemini-4-neon", "name": "Gemini 4 Neon" },
                            { "value": "gemini-4-carbon", "name": "Gemini 4 Carbon" },
                            { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" },
                            { "value": "claude-opus-4-6", "name": "Claude Opus 4.6" },
                            { "value": "gpt-5.4", "name": "GPT-5.4" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": thought,
                        "options": [
                            { "value": "low", "name": "Low" },
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" },
                            { "value": "xhigh", "name": "XHigh" }
                        ]
                    }
                ])
            };

            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let id = msg.get("id").cloned();

                recorded_srv.lock().unwrap().push(RecordedAgyRpc {
                    method: method.clone(),
                    params: params.clone(),
                });

                match method.as_str() {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo175-mock-agy", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = session_seq_srv.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-wo175-sess-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": current_model,
                                        "availableModels": [
                                            { "modelId": "gemini-4-neon", "name": "Gemini 4 Neon" },
                                            { "modelId": "gemini-4-carbon", "name": "Gemini 4 Carbon" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" },
                                            { "modelId": "claude-opus-4-6", "name": "Claude Opus 4.6" },
                                            { "modelId": "gpt-5.4", "name": "GPT-5.4" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_config_options(&current_model, &current_thought)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        active_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-wo175-loaded")
                            .to_string();
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_config_options(&current_model, &current_thought)
                                }
                            }),
                        );
                    }
                    "session/fork" => {
                        let n = session_seq_srv.fetch_add(1, Ordering::SeqCst);
                        let forked_sid = format!("agy-wo175-fork-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "sessionId": forked_sid }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        if params["configId"].as_str() == Some("model")
                            && let Some(val) = params["value"].as_str()
                        {
                            current_model = val.to_string();
                        }
                        if params["configId"].as_str() == Some("thought_level")
                            && let Some(val) = params["value"].as_str()
                        {
                            current_thought = val.to_string();
                        }
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "configOptions": make_config_options(&current_model, &current_thought)
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mid = format!("acp-msg-{}", msg_seq_srv.fetch_add(1, Ordering::SeqCst));
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "messageId": mid,
                                        "content": {
                                            "type": "text",
                                            "text": format!("ok:{current_model}")
                                        }
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn", "messageId": mid }
                            }),
                        );
                    }
                    "session/close" | "session/cancel" | "session/set_mode" => {
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });

        Ok(AgyClient::from_io(s2c_read, c2s_write))
    })
}

fn wait_for_prompt_completed(
    handle: &CoreHandle,
    guard: &mut EventSeqGuard,
    expected_thread_id: Option<&str>,
) -> (String, Option<String>) {
    let mut thread_id = expected_thread_id.unwrap_or_default().to_string();
    let mut latest_native_sid: Option<String> = None;
    let dl = Instant::now() + Duration::from_secs(10);
    while Instant::now() < dl {
        match wait_event(handle, guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => {
                if thread_id.is_empty() {
                    thread_id = thread.id;
                }
            }
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id,
            } if !thread_id.is_empty() && t == thread_id => {
                if native_session_id.is_some() {
                    latest_native_sid = native_session_id;
                }
            }
            CoreEvent::ThreadStateUpdated {
                thread_id: t,
                state: ThreadRunState::Completed,
                ..
            } if !thread_id.is_empty() && t == thread_id => {
                return (thread_id, latest_native_sid);
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => {}
        }
    }
    panic!("timed out waiting for ThreadRunState::Completed for thread '{thread_id}'");
}

#[test]
fn wo175_agy_session_new_load_fork_and_cross_family_switch_e2e() {
    let root = temp_wo175_dir("e2e");
    let workspace = root.join("ws");
    let rules_dir = root.join("gemini-rules");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    std::fs::create_dir_all(&rules_dir).expect("create gemini rules dir");
    let db_path = root.join("workbench.db");
    let rules_dir_str = rules_dir.to_string_lossy().into_owned();

    let _env_lock = AGY_RULES_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _env_guard = ScopedAgyRulesDirEnv::set(Some(rules_dir.as_os_str()));

    let recorded: Arc<Mutex<Vec<RecordedAgyRpc>>> = Arc::new(Mutex::new(Vec::new()));
    let session_seq = Arc::new(AtomicU64::new(1));

    // --- Runtime 1: session/new, same-family reuse, session/fork, cross-family reset ---
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
        Some(make_wo175_mock_agy_factory(
            Arc::clone(&recorded),
            Arc::clone(&session_seq),
        )),
    );
    let mut guard = EventSeqGuard::new();

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: workspace.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&handle, &mut guard).event {
            break project.id;
        }
    };

    // 1. New Gemini thread -> `session/new` MUST carry `additionalDirectories: [rules_dir]`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "Turn 1 gemini-4-neon".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let (tid, sid1_opt) = wait_for_prompt_completed(&handle, &mut guard, None);
    let sid1 = sid1_opt.expect("turn 1 native session id");
    assert_eq!(sid1, "agy-wo175-sess-1");

    {
        let calls = recorded.lock().unwrap();
        let new_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/new").collect();
        assert_eq!(new_calls.len(), 1);
        assert_eq!(
            new_calls[0].params.get("additionalDirectories"),
            Some(&json!([rules_dir_str]))
        );
    }

    // 2. Same-family switch (`gemini-4-neon` -> `gemini-4-carbon`) MUST reuse `sid1` via
    //    `session/set_config_option` without closing or creating a new native session.
    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("gemini-4-carbon".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut saw_same_family_update = false;
    while Instant::now() < dl && !saw_same_family_update {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: None,
            } if t == tid => {
                panic!("same-family Gemini switch must NOT reset native session");
            }
            CoreEvent::ThreadConfigUpdated {
                thread_id: t,
                model_id,
                ..
            } if t == tid && model_id.as_deref() == Some("gemini-4-carbon") => {
                saw_same_family_update = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(saw_same_family_update);

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "Turn 2 gemini-4-carbon".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let (_, sid2_opt) = wait_for_prompt_completed(&handle, &mut guard, Some(&tid));
    assert!(
        sid2_opt.is_none(),
        "same-family turn must reuse existing native session without rebinding"
    );
    {
        let calls = recorded.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| c.method == "session/new").count(),
            1,
            "same-family switch must not spawn a second session/new"
        );
        assert_eq!(
            calls.iter().filter(|c| c.method == "session/close").count(),
            0,
            "same-family switch must not call session/close"
        );
        assert!(
            calls.iter().any(|c| c.method == "session/set_config_option"
                && c.params["configId"] == "model"
                && c.params["value"] == "gemini-4-carbon"),
            "same-family switch must update model via session/set_config_option"
        );
    }

    // 3. Invalid cross-family model must error cleanly WITHOUT resetting live session.
    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("claude-does-not-exist".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut saw_invalid_err = false;
    while Instant::now() < dl && !saw_invalid_err {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: None,
            } if t == tid => {
                panic!("invalid cross-family model must NOT reset live session");
            }
            CoreEvent::Error { operation, message } if operation == "UpdateThreadConfig" => {
                assert!(message.contains("claude-does-not-exist"));
                saw_invalid_err = true;
            }
            _ => {}
        }
    }
    assert!(saw_invalid_err);

    // 4. Native fork of Gemini thread -> `session/fork` MUST pass `additionalDirectories: [rules_dir]`.
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut forked_gemini_ok = false;
    while Instant::now() < dl && !forked_gemini_ok {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked { fork_info, .. } => {
                assert_eq!(fork_info.fork_mode, ForkMode::Native);
                forked_gemini_ok = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected fork error in {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(forked_gemini_ok);
    {
        let calls = recorded.lock().unwrap();
        let fork_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/fork").collect();
        assert_eq!(fork_calls.len(), 1);
        assert_eq!(
            fork_calls[0].params.get("additionalDirectories"),
            Some(&json!([rules_dir_str]))
        );
    }

    // 5. Cross-family switch (`gemini-4-carbon` -> `claude-sonnet-4-5`) via `UpdateThreadConfig`
    //    MUST close `sid1`, reset `native_session_id = None`, and next prompt MUST open a clean
    //    `session/new` WITHOUT `additionalDirectories`.
    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut saw_reset_none = false;
    let mut saw_claude_cfg = false;
    while Instant::now() < dl && !(saw_reset_none && saw_claude_cfg) {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: None,
            } if t == tid => {
                saw_reset_none = true;
            }
            CoreEvent::ThreadConfigUpdated {
                thread_id: t,
                model_id,
                ..
            } if t == tid && model_id.as_deref() == Some("claude-sonnet-4-5") => {
                saw_claude_cfg = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(saw_reset_none && saw_claude_cfg);

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "Turn 3 claude-sonnet-4-5".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let (_, claude_sid_opt) = wait_for_prompt_completed(&handle, &mut guard, Some(&tid));
    let claude_sid = claude_sid_opt.expect("fresh claude native session id");
    assert_ne!(claude_sid, sid1, "cross-family switch must allocate a new native session");

    {
        let calls = recorded.lock().unwrap();
        assert!(
            calls.iter().any(|c| c.method == "session/close" && c.params["sessionId"] == sid1),
            "old Gemini native session must be closed on cross-family switch"
        );
        let new_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/new").collect();
        assert_eq!(new_calls.len(), 2);
        assert!(
            new_calls[1].params.get("additionalDirectories").is_none(),
            "Claude session/new must NOT pass additionalDirectories"
        );
    }

    // 6. Native fork of Claude thread -> `session/fork` MUST omit `additionalDirectories`.
    handle
        .try_send(UiCommand::ForkThread {
            source_thread_id: tid.clone(),
            fork_from_item_seq: None,
            fork_from_item_id: None,
            remote_host_id: None,
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut forked_claude_ok = false;
    while Instant::now() < dl && !forked_claude_ok {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::ThreadForked { fork_info, .. } => {
                assert_eq!(fork_info.fork_mode, ForkMode::Native);
                forked_claude_ok = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected claude fork error in {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(forked_claude_ok);
    {
        let calls = recorded.lock().unwrap();
        let fork_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/fork").collect();
        assert_eq!(fork_calls.len(), 2);
        assert!(
            fork_calls[1].params.get("additionalDirectories").is_none(),
            "Claude session/fork must omit additionalDirectories"
        );
    }

    // 7. Same-family Claude switch (`claude-sonnet-4-5` -> `claude-opus-4-6`) reuses `claude_sid`.
    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("claude-opus-4-6".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut saw_opus_cfg = false;
    while Instant::now() < dl && !saw_opus_cfg {
        match wait_event(&handle, &mut guard).event {
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: None,
            } if t == tid => {
                panic!("same-family Claude switch must NOT reset native session");
            }
            CoreEvent::ThreadConfigUpdated {
                thread_id: t,
                model_id,
                ..
            } if t == tid && model_id.as_deref() == Some("claude-opus-4-6") => {
                saw_opus_cfg = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(saw_opus_cfg);

    // 8. Cross-family switch back via direct `SubmitPrompt` (`claude-opus-4-6` -> `gemini-4-neon`)
    //    MUST reset `claude_sid` and open a clean Gemini `session/new` with `additionalDirectories`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "Turn 4 back to gemini-4-neon".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let (_, gemini_sid2_opt) = wait_for_prompt_completed(&handle, &mut guard, Some(&tid));
    let gemini_sid2 = gemini_sid2_opt.expect("fresh gemini native session id");
    assert_ne!(gemini_sid2, claude_sid);
    {
        let calls = recorded.lock().unwrap();
        let new_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/new").collect();
        assert_eq!(new_calls.len(), 3);
        assert_eq!(
            new_calls[2].params.get("additionalDirectories"),
            Some(&json!([rules_dir_str]))
        );
    }

    handle.shutdown();

    // --- Runtime 2: cold resume (`session/load`) on Gemini thread passes `additionalDirectories` ---
    let handle2 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
        Some(make_wo175_mock_agy_factory(
            Arc::clone(&recorded),
            Arc::clone(&session_seq),
        )),
    );
    let mut guard2 = EventSeqGuard::new();

    handle2
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "Turn 5 cold resume gemini".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let (_, resumed_sid_opt) = wait_for_prompt_completed(&handle2, &mut guard2, Some(&tid));
    assert_eq!(resumed_sid_opt.as_deref(), Some(gemini_sid2.as_str()));

    {
        let calls = recorded.lock().unwrap();
        let load_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/load").collect();
        assert_eq!(load_calls.len(), 1);
        assert_eq!(load_calls[0].params["sessionId"], gemini_sid2);
        assert_eq!(
            load_calls[0].params.get("additionalDirectories"),
            Some(&json!([rules_dir_str]))
        );
    }

    handle2.shutdown();

    // --- Runtime 3: cold cross-family switch via `UpdateThreadConfig` clears persisted session ---
    let handle3 = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        CoreRuntimeConfig::default().with_control_pipe(false),
        None,
        None,
        Some(make_wo175_mock_agy_factory(
            Arc::clone(&recorded),
            Arc::clone(&session_seq),
        )),
    );
    let mut guard3 = EventSeqGuard::new();

    handle3
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    let dl = Instant::now() + Duration::from_secs(5);
    let mut saw_cold_reset_none = false;
    let mut saw_cold_claude_cfg = false;
    while Instant::now() < dl && !(saw_cold_reset_none && saw_cold_claude_cfg) {
        match wait_event(&handle3, &mut guard3).event {
            CoreEvent::NativeSessionUpdated {
                thread_id: t,
                native_session_id: None,
            } if t == tid => {
                saw_cold_reset_none = true;
            }
            CoreEvent::ThreadConfigUpdated {
                thread_id: t,
                model_id,
                ..
            } if t == tid && model_id.as_deref() == Some("claude-sonnet-4-5") => {
                saw_cold_claude_cfg = true;
            }
            CoreEvent::Error { operation, message } => {
                panic!("unexpected error in {operation}: {message}");
            }
            _ => {}
        }
    }
    assert!(saw_cold_reset_none && saw_cold_claude_cfg);

    handle3
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "Turn 6 cold switch to claude".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let (_, cold_claude_sid_opt) = wait_for_prompt_completed(&handle3, &mut guard3, Some(&tid));
    let cold_claude_sid = cold_claude_sid_opt.expect("fresh native session after cold switch");
    assert_ne!(cold_claude_sid, gemini_sid2);

    handle3.shutdown();

    // Final global protocol audit across ALL recorded RPCs:
    // 1. Cold switch created a fresh `session/new` without `additionalDirectories` (never `session/load`).
    // 2. Zero RPCs ever touched or injected custom `systemPrompt` (1x billing preserved).
    {
        let calls = recorded.lock().unwrap();
        assert_eq!(
            calls.iter().filter(|c| c.method == "session/load").count(),
            1,
            "cold cross-family switch must NOT call session/load on the prior Gemini session"
        );
        let new_calls: Vec<&RecordedAgyRpc> =
            calls.iter().filter(|c| c.method == "session/new").collect();
        assert_eq!(new_calls.len(), 4);
        assert!(new_calls[3].params.get("additionalDirectories").is_none());

        for call in calls.iter() {
            let serialized = call.params.to_string();
            assert!(
                !serialized.contains("systemPrompt") && !serialized.contains("system_prompt"),
                "WO-175/WO-160 hard guard: RPC '{}' must never contain systemPrompt: {serialized}",
                call.method
            );
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}
