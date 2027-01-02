use super::super::*;
use super::wait_event;
use crate::command::agy::extract_agy_native_schedule_duration;
use crate::control::{
    ControlRequest, ControlResponse, DEFAULT_CONTROL_CALL_TIMEOUT, SessionControlCommand,
};
use crate::delegation::{RegisterDelegationRequest, mark_dispatching, register_delegation};
use crate::harness::agy::AgyToolCallUpdate;
use crate::harness::agy_background::{
    DEFAULT_AGY_WAKE_EXPECT_TIMEOUT, DEFAULT_AGY_WAKE_POLL_INTERVAL,
};
use crate::model::{
    WORKBENCH_TIMER_WAKE_PREFIX, build_prompt_anchors_from_items, is_system_watch_wake_message,
    is_timer_wake_user_message, is_watch_wake_prompt_text,
};
use crate::store::{
    RegisterThreadTimerRequest, ThreadTimerListFilter, ThreadTimerState, unix_epoch_ms,
};
use std::io::{BufRead, BufReader, Write};

fn send_json_line(writer: &Arc<Mutex<Option<std::io::PipeWriter>>>, val: serde_json::Value) {
    let mut guard = writer.lock().unwrap();
    if let Some(ref mut w) = *guard {
        let s = serde_json::to_string(&val).unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
}

struct TimerWakeCodexMock {
    factory: CodexClientFactory,
    writer: Arc<Mutex<Option<std::io::PipeWriter>>>,
    received_prompts: Arc<Mutex<Vec<(String, String)>>>,
    active_turns: Arc<Mutex<Vec<(String, String)>>>,
}

impl TimerWakeCodexMock {
    fn new(hold_marker: &'static str) -> Self {
        let writer: Arc<Mutex<Option<std::io::PipeWriter>>> = Arc::new(Mutex::new(None));
        let received_prompts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let active_turns: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

        let writer_f = Arc::clone(&writer);
        let prompts_f = Arc::clone(&received_prompts);
        let turns_f = Arc::clone(&active_turns);

        let factory: CodexClientFactory = Arc::new(move || {
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, s2c_write) = std::io::pipe().unwrap();

            let w_slot = Arc::clone(&writer_f);
            *w_slot.lock().unwrap() = Some(s2c_write);

            let prompts_srv = Arc::clone(&prompts_f);
            let turns_srv = Arc::clone(&turns_f);
            let next_tid = AtomicU64::new(1);
            let next_turn = AtomicU64::new(1);

            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        continue;
                    };
                    let Some(method) = msg.get("method").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "userAgent": "mock-codex/wo192",
                                    "codexHome": "/tmp/codex",
                                    "platformFamily": "windows",
                                    "platformOs": "windows"
                                }
                            }),
                        ),
                        "initialized" => {}
                        "model/list" => send_json_line(
                            &w_slot,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "data": [], "nextCursor": null }
                            }),
                        ),
                        "thread/start" => {
                            let n = next_tid.fetch_add(1, Ordering::SeqCst);
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": format!("codex-wo192-thr-{n}") },
                                        "model": "gpt-5.3-codex",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "thread/resume" => {
                            let native_tid = msg["params"]["threadId"]
                                .as_str()
                                .unwrap_or("codex-wo192-resumed")
                                .to_string();
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": native_tid },
                                        "model": "gpt-5.3-codex",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "turn/start" => {
                            let native_tid = msg["params"]["threadId"]
                                .as_str()
                                .unwrap_or("codex-wo192-thr-1")
                                .to_string();
                            let prompt_text = msg["params"]["input"]
                                .as_array()
                                .and_then(|arr| arr.first())
                                .and_then(|item| item.get("text"))
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            prompts_srv
                                .lock()
                                .unwrap()
                                .push((native_tid.clone(), prompt_text.clone()));
                            let tseq = next_turn.fetch_add(1, Ordering::SeqCst);
                            let turn_id = format!("turn-wo192-{tseq}");
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "turn": { "id": turn_id, "status": "inProgress" }
                                    }
                                }),
                            );
                            send_json_line(
                                &w_slot,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": {
                                        "threadId": native_tid,
                                        "turn": { "id": turn_id, "status": "inProgress" }
                                    }
                                }),
                            );
                            if prompt_text.contains(hold_marker) {
                                turns_srv.lock().unwrap().push((native_tid, turn_id));
                            } else {
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "method": "item/completed",
                                        "params": {
                                            "threadId": native_tid,
                                            "turnId": turn_id,
                                            "item": {
                                                "id": format!("assistant-{tseq}"),
                                                "type": "agentMessage",
                                                "text": format!("ack:{tseq}")
                                            }
                                        }
                                    }),
                                );
                                send_json_line(
                                    &w_slot,
                                    serde_json::json!({
                                        "method": "turn/completed",
                                        "params": {
                                            "threadId": native_tid,
                                            "turn": { "id": turn_id, "status": "completed" }
                                        }
                                    }),
                                );
                            }
                        }
                        _ => {}
                    }
                }
            });

            let client = CodexClient::from_io(s2c_read, c2s_write, None);
            client.initialize()?;
            Ok(client)
        });

        Self {
            factory,
            writer,
            received_prompts,
            active_turns,
        }
    }

    fn complete_held_turn(&self) {
        let held = {
            let mut guard = self.active_turns.lock().unwrap();
            guard.pop().expect("expected held turn")
        };
        let (native_tid, turn_id) = held;
        send_json_line(
            &self.writer,
            serde_json::json!({
                "method": "item/completed",
                "params": {
                    "threadId": native_tid,
                    "turnId": turn_id,
                    "item": {
                        "id": format!("assistant-released-{turn_id}"),
                        "type": "agentMessage",
                        "text": "released held turn"
                    }
                }
            }),
        );
        send_json_line(
            &self.writer,
            serde_json::json!({
                "method": "turn/completed",
                "params": {
                    "threadId": native_tid,
                    "turn": { "id": turn_id, "status": "completed" }
                }
            }),
        );
    }

    fn close_writer(&self) {
        *self.writer.lock().unwrap() = None;
    }

    fn prompt_texts(&self) -> Vec<String> {
        self.received_prompts
            .lock()
            .unwrap()
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }
}

impl Drop for TimerWakeCodexMock {
    fn drop(&mut self) {
        self.close_writer();
    }
}

#[test]
fn wo192_timer_wake_e2e_preserves_idle_state_delivers_when_idle_defers_when_busy_and_clean_anchors()
{
    let mock = TimerWakeCodexMock::new("HOLD_USER_TURN");
    let cfg = CoreRuntimeConfig::default().with_control_pipe(false);
    let runtime = CoreRuntime::spawn_in_memory_with_all_factories(
        cfg,
        Some(Arc::clone(&mock.factory)),
        None,
        None,
    );
    let mut guard = EventSeqGuard::new();

    let ws_dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo192-e2e-{}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::create_dir_all(&ws_dir);
    runtime
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let ws_id = loop {
        if let CoreEvent::WorkspaceOpened { project, .. } = wait_event(&runtime, &mut guard).event {
            break project.id;
        }
    };

    // 1. Run an initial user turn to completion so the thread is idle (`Completed`).
    runtime
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "初始化会话".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let mut thread_id = String::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        match wait_event(&runtime, &mut guard).event {
            CoreEvent::PromptSubmitted { thread, .. } => thread_id = thread.id,
            CoreEvent::ThreadStateUpdated {
                thread_id: tid,
                state: ThreadRunState::Completed,
                ..
            } if !thread_id.is_empty() && tid == thread_id => break,
            _ => {}
        }
    }
    assert!(!thread_id.is_empty());

    // 2. Register a far-future timer via session control tool:
    //    MUST NOT mutate ThreadRunState to Running, and emits ThreadTimersUpdated.
    let future_reply = runtime
        .control()
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: thread_id.clone(),
                harness: HarnessKind::Codex,
                caller_principal: format!("codex:{thread_id}"),
                command: SessionControlCommand::ScheduleWake,
                arguments: serde_json::json!({
                    "after_seconds": 3600,
                    "message": "远期测试定时",
                    "request_id": "req-far-1"
                }),
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )
        .expect("schedule wake call");
    let far_timer_id = match future_reply {
        ControlResponse::SessionToolResult(reply) => {
            assert!(reply.ok, "unexpected failure: {:?}", reply.body);
            assert_eq!(reply.body["state"], serde_json::json!("armed"));
            reply.body["timer_id"].as_str().unwrap().to_string()
        }
        other => panic!("unexpected response: {other:?}"),
    };

    // Verify ThreadTimersUpdated emitted and NO ThreadStateUpdated(Running) fired.
    let mut saw_timer_update = false;
    let check_dl = Instant::now() + Duration::from_millis(400);
    while Instant::now() < check_dl {
        if let Some(ev) = runtime.recv_event_timeout(Duration::from_millis(50)) {
            let ev = guard.accept(ev).unwrap();
            match ev.event {
                CoreEvent::ThreadTimersUpdated {
                    thread_id: tid,
                    timers,
                } if tid == thread_id => {
                    if timers.iter().any(|t| t.id == far_timer_id) {
                        saw_timer_update = true;
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: tid,
                    state,
                    ..
                } if tid == thread_id => {
                    assert!(
                        !state.is_running(),
                        "registering a wake timer must NEVER flip ThreadRunState to Running"
                    );
                }
                _ => {}
            }
        }
    }
    assert!(saw_timer_update, "expected ThreadTimersUpdated for far timer");

    // Cancel the far timer via UiCommand::CancelThreadTimer.
    runtime
        .try_send(UiCommand::CancelThreadTimer {
            thread_id: thread_id.clone(),
            timer_id: far_timer_id.clone(),
        })
        .unwrap();
    let cancel_dl = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < cancel_dl, "timed out waiting for cancel event");
        if let CoreEvent::ThreadTimersUpdated {
            thread_id: tid,
            timers,
        } = wait_event(&runtime, &mut guard).event
            && tid == thread_id
            && timers.is_empty()
        {
            break;
        }
    }

    // 3. User-first, non-preemptive wake test:
    //    Start a held user turn (Running) + mark UI queue count = 1, then schedule a timer due in 120ms.
    runtime
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(thread_id.clone()),
            content: "HOLD_USER_TURN 正在处理用户请求".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let run_dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < run_dl {
        if let CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } = wait_event(&runtime, &mut guard).event
            && tid == thread_id
        {
            break;
        }
    }

    // Also report 1 UI queued user message to verify timer defers for queued user input too.
    runtime
        .try_send(UiCommand::SetThreadQueuedMessageCount {
            thread_id: thread_id.clone(),
            queued_count: 1,
        })
        .unwrap();

    let due_fire_at_ms = unix_epoch_ms() + 120;
    let reg = runtime
        .control()
        .register_thread_timer(RegisterThreadTimerRequest {
            thread_id: thread_id.clone(),
            request_id: Some("req-due-1".into()),
            message: "复查构建产物".into(),
            next_fire_at_ms: due_fire_at_ms,
        })
        .expect("register due timer");
    let due_timer_id = reg.record().id.clone();

    // Wait past fire_at_ms while thread is busy: timer MUST become `pending_delivery` and NOT dispatch yet.
    let pending_dl = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(
            Instant::now() < pending_dl,
            "timer did not transition to pending_delivery while thread was busy"
        );
        let list = runtime
            .control()
            .list_thread_timers(ThreadTimerListFilter {
                thread_id: Some(thread_id.clone()),
                include_terminal: true,
                limit: None,
            })
            .unwrap();
        if list
            .iter()
            .any(|t| t.id == due_timer_id && t.state == ThreadTimerState::PendingDelivery)
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !mock
            .prompt_texts()
            .iter()
            .any(|p| p.contains(WORKBENCH_TIMER_WAKE_PREFIX)),
        "busy thread must NOT receive timer wake prematurely"
    );

    // Finish the held user turn, while UI queued_count is STILL 1 -> must STILL defer!
    mock.complete_held_turn();
    let idle_dl = Instant::now() + Duration::from_secs(4);
    while Instant::now() < idle_dl {
        if let CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Completed,
            ..
        } = wait_event(&runtime, &mut guard).event
            && tid == thread_id
        {
            break;
        }
    }
    thread::sleep(Duration::from_millis(120));
    assert!(
        !mock
            .prompt_texts()
            .iter()
            .any(|p| p.contains(WORKBENCH_TIMER_WAKE_PREFIX)),
        "timer wake must stay deferred while UI still has queued user messages"
    );

    // Clear UI queued_count = 0 -> CoreWorker drains pending timer immediately!
    runtime
        .try_send(UiCommand::SetThreadQueuedMessageCount {
            thread_id: thread_id.clone(),
            queued_count: 0,
        })
        .unwrap();

    let mut saw_timer_origin = false;
    let mut wake_user_item: Option<TranscriptItem> = None;
    let wake_dl = Instant::now() + Duration::from_secs(6);
    while Instant::now() < wake_dl {
        if let Some(seq_ev) = runtime.recv_event_timeout(Duration::from_millis(100)) {
            let seq_ev = guard.accept(seq_ev).unwrap();
            match seq_ev.event {
                CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    origin,
                    ..
                } if thread.id == thread_id => {
                    if let SubmitOrigin::TimerWake { timer_ids } = origin {
                        assert_eq!(timer_ids, vec![due_timer_id.clone()]);
                        saw_timer_origin = true;
                        wake_user_item = Some(user_item.item);
                    }
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id: tid,
                    state: ThreadRunState::Completed,
                    ..
                } if saw_timer_origin && tid == thread_id => break,
                _ => {}
            }
        }
    }
    assert!(saw_timer_origin, "expected SubmitOrigin::TimerWake delivery");

    // Verify timer reached `delivered` in SQLite.
    let final_timers = runtime
        .control()
        .list_thread_timers(ThreadTimerListFilter {
            thread_id: Some(thread_id.clone()),
            include_terminal: true,
            limit: None,
        })
        .unwrap();
    let delivered = final_timers
        .iter()
        .find(|t| t.id == due_timer_id)
        .expect("due timer row");
    assert_eq!(delivered.state, ThreadTimerState::Delivered);

    // Verify delivered wake payload carries prefix, timer_id, scheduled_for, and message.
    let wake_prompt = mock
        .prompt_texts()
        .into_iter()
        .find(|p| p.contains(WORKBENCH_TIMER_WAKE_PREFIX))
        .expect("mock Codex must receive [workbench timer wake]");
    assert!(wake_prompt.contains(&due_timer_id));
    assert!(wake_prompt.contains("scheduled_for="));
    assert!(wake_prompt.contains("复查构建产物"));

    // Verify SubmitOrigin::TimerWake message does NOT pollute prompt rail anchors or edit-rerun.
    let wake_item = wake_user_item.expect("wake TranscriptItem");
    if let TranscriptItem::UserMessage { ref content, .. } = wake_item {
        assert!(is_timer_wake_user_message(content));
        assert!(is_system_watch_wake_message(content));
        assert!(is_watch_wake_prompt_text(content));
    } else {
        panic!("expected UserMessage item");
    }
    let u1 = TranscriptItem::user("u1", "初始化会话", "刚刚");
    let u2 = TranscriptItem::user("u2", "用户后续追问", "刚刚");
    let anchors = build_prompt_anchors_from_items([(1_i64, &u1), (2_i64, &wake_item), (3_i64, &u2)]);
    assert_eq!(anchors.len(), 2, "timer wake must never create a prompt anchor");
    assert_eq!(anchors[0].item_id, "u1");
    assert_eq!(anchors[1].item_id, "u2");

    // 4. Verify active delegated child thread is rejected with HTTP 403.
    let child_tid = {
        let child_res = runtime
            .control()
            .call(
                ControlRequest::RegisterDelegation(RegisterDelegationRequest {
                    caller_principal: format!("codex:{thread_id}"),
                    request_id: "del-wo192-child".into(),
                    payload_hash: "wo192-child-hash".into(),
                    parent_thread_id: Some(thread_id.clone()),
                    target_host_id: None,
                    workspace_id: ws_id.clone(),
                    harness: HarnessKind::Codex,
                    worktree_branch: None,
                    worktree_base_ref: None,
                }),
                DEFAULT_CONTROL_CALL_TIMEOUT,
            )
            .unwrap();
        let del_id = match child_res {
            ControlResponse::DelegationRegistered(out) => out.record().id.clone(),
            other => panic!("unexpected: {other:?}"),
        };
        runtime
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "子会话占位".into(),
                harness: HarnessKind::Codex,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::Delegation {
                    request_id: "del-wo192-child".into(),
                    parent_thread_id: thread_id.clone(),
                },
                references: Vec::new(),
            })
            .unwrap();
        let mut ctid = String::new();
        let cdl = Instant::now() + Duration::from_secs(4);
        while Instant::now() < cdl {
            if let CoreEvent::PromptSubmitted { thread, .. } = wait_event(&runtime, &mut guard).event
                && thread.id != thread_id
            {
                ctid = thread.id;
                break;
            }
        }
        assert!(!ctid.is_empty());
        let _ = runtime
            .control()
            .mark_delegation_dispatching(del_id, Some(ctid.clone()))
            .unwrap();
        ctid
    };
    let child_wake_reply = runtime
        .control()
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: child_tid.clone(),
                harness: HarnessKind::Codex,
                caller_principal: format!("codex:{child_tid}"),
                command: SessionControlCommand::ScheduleWake,
                arguments: serde_json::json!({
                    "after_seconds": 60,
                    "message": "子会话不允许自设唤醒"
                }),
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )
        .unwrap();
    match child_wake_reply {
        ControlResponse::SessionToolResult(reply) => {
            assert!(!reply.ok);
            assert_eq!(reply.status_code, 403);
            assert_eq!(
                reply.body["error"],
                serde_json::json!("delegated_child_timer_forbidden")
            );
        }
        other => panic!("unexpected response: {other:?}"),
    }

    mock.close_writer();
    runtime.shutdown_sync();
}

#[test]
fn wo192_agy_native_run_schedule_duration_exempts_watchdog_until_grace_expires() {
    // 1. Parser precision: matches native `schedule` / `Run schedule` with positive DurationSeconds,
    //    rejects recurring CronExpression and unrelated `run_command` tools.
    let valid_update = AgyToolCallUpdate {
        tool_call_id: "call-sched-1".into(),
        name: Some("schedule".into()),
        title: Some("Run schedule".into()),
        kind: Some("other".into()),
        status: Some("in_progress".into()),
        args: Some(serde_json::json!({
            "input": {
                "DurationSeconds": 120,
                "Prompt": "check deploy"
            }
        })),
        raw_output: None,
        content: Vec::new(),
        locations: Vec::new(),
    };
    assert_eq!(
        extract_agy_native_schedule_duration(&valid_update),
        Some(Duration::from_secs(120))
    );

    let title_only_update = AgyToolCallUpdate {
        tool_call_id: "call-sched-2".into(),
        name: None,
        title: Some("Run schedule".into()),
        kind: None,
        status: Some("in_progress".into()),
        args: Some(serde_json::json!({ "duration_seconds": "45" })),
        raw_output: None,
        content: Vec::new(),
        locations: Vec::new(),
    };
    assert_eq!(
        extract_agy_native_schedule_duration(&title_only_update),
        Some(Duration::from_secs(45))
    );

    let cron_update = AgyToolCallUpdate {
        args: Some(serde_json::json!({
            "CronExpression": "*/5 * * * *",
            "DurationSeconds": 120
        })),
        ..valid_update.clone()
    };
    assert_eq!(extract_agy_native_schedule_duration(&cron_update), None);

    let shell_update = AgyToolCallUpdate {
        tool_call_id: "call-cmd-1".into(),
        name: Some("run_command".into()),
        title: Some("Run schedule check".into()),
        kind: Some("execute".into()),
        status: Some("in_progress".into()),
        args: Some(serde_json::json!({ "DurationSeconds": 120 })),
        raw_output: None,
        content: Vec::new(),
        locations: Vec::new(),
    };
    assert_eq!(extract_agy_native_schedule_duration(&shell_update), None);

    // 2. Watchdog exemption during `DurationSeconds + AGY_NATIVE_SCHEDULE_WATCHDOG_GRACE`,
    //    and normal stall detection once past grace!
    let mut db = WorkbenchDb::open_in_memory().unwrap();
    let now_ms = 1_760_100_000_000_i64;
    let ws = db
        .open_or_create_project(r"D:\repo\wo192-watchdog", now_ms)
        .unwrap();
    let parent = db
        .create_thread(&ws.id, "父会话", HarnessKind::Codex, None, None, None, now_ms)
        .unwrap();
    let child = db
        .create_thread(&ws.id, "子会话", HarnessKind::Agy, None, None, None, now_ms)
        .unwrap();
    let del = register_delegation(
        &mut db,
        &RegisterDelegationRequest {
            caller_principal: format!("codex:{}", parent.id),
            request_id: "req-agy-sched-watchdog".into(),
            payload_hash: "wo192-wd-hash".into(),
            parent_thread_id: Some(parent.id.clone()),
            target_host_id: None,
            workspace_id: ws.id.clone(),
            harness: HarnessKind::Agy,
            worktree_branch: None,
            worktree_base_ref: None,
        },
        now_ms,
    )
    .unwrap()
    .record()
    .clone();
    db.set_thread_lineage(&child.id, Some(&parent.id), Some(&del.id), now_ms)
        .unwrap();
    let _ = mark_dispatching(&mut db, &del.id, Some(&child.id), now_ms).unwrap();
    db.update_thread_state_and_metrics(
        &child.id,
        &ThreadRunState::Running {
            action_summary: "等待原生 schedule 定时（120s）".into(),
        },
        &TurnMetrics::empty(),
        now_ms,
    )
    .unwrap();

    let started_at = Instant::now() - Duration::from_secs(200);
    let (async_tx, async_rx) = flume::bounded(8);
    let (ctrl_tx, _ctrl_rx) = flume::bounded(8);
    let mut worker = CoreWorker {
        db,
        seq_gen: SeqGenerator::new(),
        subscriptions: EventSubscriptionRegistry::new(),
        shared: Arc::new(SharedChannelState::default()),
        async_result_tx: async_tx,
        async_result_rx: Some(async_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory: None,
        codex_client: None,
        codex_catalog: Vec::new(),
        pi_factory: None,
        agy_factory: None,
        agy_native_home: None,
        acp_factories: BTreeMap::new(),
        opencode_mode: CoreOpenCodeMode::Disabled,
        codex_mode: CoreCodexMode::Disabled,
        pi_mode: CorePiMode::Disabled,
        agy_quota_mode: CoreAgyMode::Disabled,
        btw_tasks: HashMap::new(),
        btw_finished_workers: Vec::new(),
        composer_predictor: Default::default(),
        agy_quota: None,
        agy_quota_in_flight: false,
        agy_quota_worker: None,
        agy_quota_done_rx: None,
        agy_quota_last_fetched_at: None,
        agy_quota_failure_count: 0,
        price_catalog: Arc::new(ModelPriceCatalog::builtin()),
        agy_usage_generations: HashMap::new(),
        agy_usage_in_flight: HashSet::new(),
        agy_usage_queued: HashMap::new(),
        codex_last_billed_totals: HashMap::new(),
        agy_native_reader: Arc::new(FsAgyNativeStateReader::new(None)),
        agy_idle_reclaim_timeout: None,
        agy_wake_poll_interval: DEFAULT_AGY_WAKE_POLL_INTERVAL,
        agy_wake_expect_timeout: DEFAULT_AGY_WAKE_EXPECT_TIMEOUT,
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::new(),
        agy_config_options: HashMap::new(),
        agy_available_models: HashMap::new(),
        agy_prompt_image_support: HashMap::new(),
        agy_current_modes: HashMap::new(),
        agy_pending_mode_restore: HashMap::new(),
        agy_pending_recycle_threads: HashMap::new(),
        pending_remote_acp_steer_replies: HashMap::new(),
        active_agy_turns: HashMap::from([(
            child.id.clone(),
            ActiveAgyTurn {
                in_flight_prompt_ids: HashSet::from([1]),
                executed_model_id: None,
                started_at,
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: "等待原生 schedule 定时（120s）".into(),
                turn_metrics: TurnMetrics::empty(),
                active_text_item_id: None,
                active_text_message_id: None,
                last_persisted_text_item_id: None,
                prediction: Default::default(),
                unfinished_frames: Vec::new(),
                deferred_steers: None,
                active_thought_item_id: None,
                in_flight_thought: FilteredText::default(),
                tools_by_wire_id: HashMap::new(),
                completed_tool_file: None,
                confirmed_file_changes: Vec::new(),
                prompt_is_compact: false,
                emitted_assistant_text: false,
            },
        )]),
        agy_inflight_tools_by_wire_id: HashMap::from([(
            child.id.clone(),
            HashMap::from([(
                "call-sched-1".to_string(),
                ActiveAgyToolState {
                    item_id: "tool-1".into(),
                    update: valid_update,
                    saved_payload: None,
                    saved_raw_output: false,
                    started_at,
                },
            )]),
        )]),
        agy_aborted_prompt_ids: HashMap::new(),
        pending_agy_interactions: HashMap::new(),
        agy_lifecycles: HashMap::new(),
        agy_last_activity_at: HashMap::new(),
        agy_auto_reclaim_blocked_kinds: HashMap::new(),
        agy_reclaim_done_rxs: HashMap::new(),
        agy_reclaim_workers: HashMap::new(),
        last_agy_resume_latency_ms: None,
        last_agy_resumed_session_id: None,
        agy_background_trackers: HashMap::new(),
        agy_wake_observers: HashMap::new(),
        agy_last_emitted_bg_status: HashMap::new(),
        pi_idle_reclaim_timeout: None,
        pi_clients: HashMap::new(),
        pi_catalog: Vec::new(),
        pi_thinking_levels: Vec::new(),
        active_pi_turns: HashMap::new(),
        next_pi_turn_token: 1,
        pi_aborted_turn_tokens: HashMap::new(),
        pi_compacting_threads: HashSet::new(),
        pi_lifecycles: HashMap::new(),
        pi_last_activity_at: HashMap::new(),
        pi_auto_reclaim_blocked_kinds: HashMap::new(),
        pi_reclaim_done_rxs: HashMap::new(),
        pi_reclaim_workers: HashMap::new(),
        last_pi_resume_latency_ms: None,
        last_pi_resumed_session_id: None,
        pending_pi_interactions: HashMap::new(),
        codex_lifecycle: ProcessLifecycleQueue::new(),
        codex_hosted_threads: HashSet::new(),
        compacting_threads: HashSet::new(),
        interrupting_turns: HashMap::new(),
        pending_codex_interrupts: Vec::new(),
        active_background_tasks: HashMap::new(),
        reclaim_done_rx: None,
        reclaim_worker: None,
        last_resume_latency_ms: None,
        last_resumed_session_id: None,
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        prediction_tails: Default::default(),
        active_turns: HashMap::new(),
        cancelled_codex_turns: HashMap::new(),
        codex_cancelled_unconfirmed_launches: HashMap::new(),
        pending_server_requests: HashMap::new(),
        pending_disconnect_checks: HashMap::new(),
        pending_disconnect_retries: HashMap::new(),
        last_completed_turn_ids: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
        control_pipe_name: None,
        session_credentials: SessionCredentialRegistry::new(),
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        in_flight_timer_wakes: HashMap::new(),
        last_posted_timer_wake_digests: HashMap::new(),
        ui_queued_message_counts: HashMap::new(),
        watchdog: Watchdog::from_runtime(
            &CoreRuntimeConfig::default()
                .with_child_stall_check_timeout(Some(Duration::from_secs(60)))
                .with_stall_observation_window(Duration::from_secs(10)),
        ),
        child_turn_last_activity_at: HashMap::from([(child.id.clone(), started_at)]),
        host_identity: HostIdentity::generate_ephemeral().unwrap(),
        pairing_nonces: PairingNonceRegistry::new(),
        active_pairing_attempts: HashMap::new(),
        active_pairing_dedup_keys: HashMap::new(),
        peer_trust_store: LivePeerTrustStore::new(),
        peer_shared: Arc::new(PeerRuntimeShared::new()),
        peer_net: Arc::new(PeerNetworkRuntime::new()),
        peer_control_client: ControlClient::new(ctrl_tx),
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_ext_op_seq: Arc::new(AtomicU64::new(0)),
        remote_proposals_latest_seq: 0,
        remote_pins_latest_seq: 0,
        capabilities_refresh_epoch: HashMap::new(),
        remote_index_subscriptions: HashMap::new(),
        remote_index_sub_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        remote_uploads: crate::peer::RemoteUploadStore::new(),
        peer_relay_url: None,
        peer_relay_token: None,
        peer_relay_tls: RelayTlsConfig::SystemRoots,
        peer_disable_direct_for_test: false,
        next_local_import_batch_id: 0,
        active_local_imports: HashMap::new(),
        local_session_cancel: Arc::new(AtomicBool::new(false)),
        local_session_workers: Vec::new(),
        long_session_policy: Default::default(),
        long_session_enabled_threads: HashSet::new(),
        long_session_states: HashMap::new(),
        handoff_state: handoff::HandoffRuntimeState::default(),
        thread_mailbox: long_session::ThreadMailbox::new(),
        mcp_bridge_config: crate::mcp_bridge::McpBridgeConfig::default(),
        mcp_bridge_shared: Arc::new(crate::mcp_bridge::McpBridgeSharedState::new(
            String::new(),
            false,
            Vec::new(),
            None,
        )),
        mcp_bridge_handle: None,
        mcp_bridge_last_error: None,
        db_file_path: None,
        enable_os_scheduler_sync: false,
        schedule_endpoint_path: None,
        active_scheduled_runs_by_thread: HashMap::new(),
        context_runtime: Default::default(),
    };

    // Register native `schedule(DurationSeconds=120)` starting at `started_at`.
    // Grace deadline is `started_at + 120s + 30s = started_at + 150s`.
    assert!(worker.register_agy_native_schedule_wait(
        &child.id,
        "call-sched-1",
        Duration::from_secs(120),
        started_at,
    ));
    // Re-registering same wire_id returns false (dedup hint).
    assert!(!worker.register_agy_native_schedule_wait(
        &child.id,
        "call-sched-1",
        Duration::from_secs(120),
        started_at,
    ));

    // At t = started_at + 90s (> 60s stall threshold, < 150s grace deadline): MUST NOT alert!
    let t_during_wait = started_at + Duration::from_secs(90);
    assert!(worker.has_unexpired_agy_native_schedule_wait(&child.id, t_during_wait));
    worker.check_stalled_child_threads_at(t_during_wait, now_ms + 90_000);
    assert!(
        worker.watchdog.alerts.is_empty(),
        "watchdog must NOT false-alarm during native schedule DurationSeconds + grace"
    );

    // At t = started_at + 160s (> 120s + 30s grace deadline): MUST alert normally!
    let t_past_grace = started_at + Duration::from_secs(160);
    assert!(!worker.has_unexpired_agy_native_schedule_wait(&child.id, t_past_grace));
    worker.check_stalled_child_threads_at(t_past_grace, now_ms + 160_000);
    assert!(
        worker.watchdog.alerts.contains_key(&child.id),
        "watchdog must resume normal stall alerting once DurationSeconds + grace expires"
    );

    // Clearing the tool clears the wait entry immediately.
    worker.clear_agy_native_schedule_wait(&child.id, "call-sched-1");
    assert!(!worker.has_unexpired_agy_native_schedule_wait(&child.id, t_during_wait));
}
