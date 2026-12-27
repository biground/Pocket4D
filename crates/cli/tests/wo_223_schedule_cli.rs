//! End-to-end integration tests for `p4d-cli schedule` full lifecycle management (`WO-223`):
//! - Offline SQLite CRUD (`create` with `--fallback` / `--fallback-on`, `list`, `status`,
//!   `update` including `--clear-fallbacks`, `disable`, `enable`, `delete`)
//! - Online Named Pipe / Unix socket control plane routing via `P4D_CONTROL_PIPE` + `P4D_SESSION_TOKEN`
//!   against a live `CoreRuntime`, verifying real-time `CoreEvent::ScheduledTaskUpserted` /
//!   `ScheduledTasksUpdated` delivery to desktop subscribers
//! - End-to-end consistency between `format_scheduled_task_cli_command` and real `p4d-cli` execution

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig, UiCommand};
use workbench_core::control::{
    ENV_P4D_CONTROL_PIPE, ENV_P4D_SESSION_TOKEN, ENV_SB_CONTROL_PIPE, ENV_SB_SESSION_TOKEN,
    ENV_WORKBENCH_CONTROL_PIPE, ENV_WORKBENCH_SESSION_TOKEN,
};
use workbench_core::model::{HarnessKind, ThinkingLevel};
use workbench_core::process::{ENV_P4D_PARENT_PID, ENV_SB_PARENT_PID, ENV_WORKBENCH_PARENT_PID};
use workbench_core::schedule::{
    CliShellKind, ScheduleSpec, ScheduleWeekday, ScheduledTaskDraft, ScheduledTaskFallbackTarget,
    ScheduledTaskFallbackTrigger, format_scheduled_task_cli_command_with_tz,
    local_tz_offset_minutes_at,
};
use workbench_core::store::{WorkbenchDb, unix_epoch_ms};

const CLI_BIN: &str = env!("CARGO_BIN_EXE_p4d-cli");

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "p4d-wo223-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_cli_raw(pipe_and_token: Option<(&str, &str)>, args: &[&str]) -> (i32, Value, String) {
    let mut cmd = Command::new(CLI_BIN);
    cmd.args(args)
        .env("P4D_DISABLE_OS_SCHEDULER_SYNC", "1")
        .env_remove(ENV_P4D_CONTROL_PIPE)
        .env_remove(ENV_P4D_SESSION_TOKEN)
        .env_remove(ENV_P4D_PARENT_PID)
        .env_remove(ENV_SB_CONTROL_PIPE)
        .env_remove(ENV_SB_SESSION_TOKEN)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_PARENT_PID);
    if let Some((pipe, token)) = pipe_and_token {
        cmd.env(ENV_P4D_CONTROL_PIPE, pipe)
            .env(ENV_P4D_SESSION_TOKEN, token);
    }
    let output = cmd.output().expect("spawn p4d-cli");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "p4d-cli stdout was not JSON (exit={code}): {err}\nstdout={stdout}\nstderr={stderr}"
        )
    });
    (code, parsed, stderr)
}

fn split_bash_words(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_ascii_whitespace() {
            if in_word {
                out.push(std::mem::take(&mut cur));
                in_word = false;
            }
            i += 1;
        } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '\'' {
            in_word = true;
            i += 2;
            while i < chars.len() && chars[i] != '\'' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    match chars[i] {
                        'n' => cur.push('\n'),
                        'r' => cur.push('\r'),
                        't' => cur.push('\t'),
                        '\\' => cur.push('\\'),
                        '\'' => cur.push('\''),
                        other => {
                            cur.push('\\');
                            cur.push(other);
                        }
                    }
                } else {
                    cur.push(chars[i]);
                }
                i += 1;
            }
            i += 1;
        } else if ch == '\'' {
            in_word = true;
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                cur.push(chars[i]);
                i += 1;
            }
            i += 1;
        } else if ch == '\\' && i + 1 < chars.len() {
            in_word = true;
            i += 1;
            cur.push(chars[i]);
            i += 1;
        } else {
            in_word = true;
            cur.push(ch);
            i += 1;
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

#[test]
fn wo_223_cli_offline_schedule_crud_fallbacks_and_formatter_e2e() {
    let dir = temp_test_dir("offline-crud");
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("my-repo");
    std::fs::create_dir_all(&ws_dir).expect("create workspace dir");
    let db_str = db_path.to_string_lossy().into_owned();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // 1. Create using workspace path + fallbacks + fallback-on
    let (code, created, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "create",
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--workspace",
            &ws_str,
            "--prompt",
            "每天汇总最新提交与测试结果",
            "--workdays",
            "09:15",
            "--harness",
            "agy",
            "--model",
            "gemini-4-neon",
            "--thinking",
            "high",
            "--permission",
            "plan",
            "--fallback",
            "pi:office/cpa/gpt-6.3-astra:max",
            "--fallback",
            "codex:gpt-5.3-codex:medium",
            "--fallback-on",
            "rate_limit,quota_exhausted,unavailable",
        ],
    );
    assert_eq!(code, 0, "create failed: {created}");
    assert_eq!(created["ok"], true);
    assert_eq!(created["mode"], "offline");
    let task_id = created["task"]["id"].as_str().expect("task id").to_string();
    let ws_id = created["task"]["workspace_id"]
        .as_str()
        .expect("workspace id")
        .to_string();
    assert_eq!(created["task"]["fallback_models"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        created["task"]["fallback_triggers"].as_array().map(Vec::len),
        Some(3)
    );

    // 2. List & Status
    let (code, list_out, _) = run_cli_raw(None, &["schedule", "list", "--db-path", &db_str]);
    assert_eq!(code, 0);
    assert_eq!(list_out["tasks"].as_array().map(Vec::len), Some(1));

    let (code, status_out, _) = run_cli_raw(
        None,
        &["schedule", "status", "--task-id", &task_id, "--db-path", &db_str],
    );
    assert_eq!(code, 0);
    assert_eq!(status_out["task"]["id"], task_id);
    assert_eq!(status_out["task"]["model_id"], "gemini-4-neon");

    // 3. Update (override name, schedule, and --clear-fallbacks)
    let (code, updated, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "update",
            "--task-id",
            &task_id,
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--name",
            "每两小时巡检",
            "--every",
            "2h",
            "--clear-fallbacks",
        ],
    );
    assert_eq!(code, 0, "update failed: {updated}");
    assert_eq!(updated["task"]["name"], "每两小时巡检");
    assert_eq!(updated["task"]["spec"]["kind"], "interval");
    assert_eq!(updated["task"]["spec"]["every_minutes"], 120);
    assert_eq!(updated["task"]["fallback_models"].as_array().map(Vec::len), Some(0));

    // 4. Disable -> Enable
    let (code, disabled, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "disable",
            "--task-id",
            &task_id,
            "--db-path",
            &db_str,
            "--no-os-sync",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(disabled["task"]["enabled"], false);
    assert!(disabled["task"]["next_run_at_ms"].is_null());

    let (code, enabled, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "enable",
            "--task-id",
            &task_id,
            "--db-path",
            &db_str,
            "--no-os-sync",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(enabled["task"]["enabled"], true);
    assert!(enabled["task"]["next_run_at_ms"].is_i64());

    // 5. Execute a command generated directly by format_scheduled_task_cli_command_with_tz!
    let tz = local_tz_offset_minutes_at(unix_epoch_ms());
    let draft = ScheduledTaskDraft {
        id: None,
        workspace_id: ws_id.clone(),
        name: "格式化往返验证".into(),
        prompt: "第一行检查\n第二行汇总 '报告' & \"指标\"".into(),
        harness: HarnessKind::Codex,
        model_id: Some("gpt-5.3-codex".into()),
        thinking_level: Some(ThinkingLevel::Medium),
        permission_mode: Some("codex-auto".into()),
        fallback_models: vec![ScheduledTaskFallbackTarget {
            harness: HarnessKind::Pi,
            model_id: Some("office/cpa/gpt-6.3-astra".into()),
            thinking_level: Some(ThinkingLevel::High),
        }],
        fallback_triggers: vec![
            ScheduledTaskFallbackTrigger::RateLimit,
            ScheduledTaskFallbackTrigger::Unavailable,
        ],
        spec: ScheduleSpec::Weekly {
            weekdays: vec![ScheduleWeekday::Mon, ScheduleWeekday::Thu],
            hour: 10,
            minute: 45,
        },
        enabled: true,
    };
    let generated = format_scheduled_task_cli_command_with_tz(&draft, None, CliShellKind::Bash, tz);
    let mut words = split_bash_words(&generated);
    assert_eq!(words.remove(0), "p4d-cli");
    words.push("--db-path".into());
    words.push(db_str.clone());
    words.push("--no-os-sync".into());
    let arg_refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let (code, gen_created, _) = run_cli_raw(None, &arg_refs);
    assert_eq!(code, 0, "generated CLI command failed: {generated}\nresp={gen_created}");
    assert_eq!(gen_created["task"]["name"], draft.name);
    assert_eq!(gen_created["task"]["prompt"], draft.prompt);
    assert_eq!(gen_created["task"]["harness"], "Codex");
    assert_eq!(gen_created["task"]["model_id"], "gpt-5.3-codex");
    assert_eq!(gen_created["task"]["thinking_level"], "Medium");
    assert_eq!(gen_created["task"]["permission_mode"], "codex-auto");
    assert_eq!(
        gen_created["task"]["fallback_models"][0]["model_id"],
        "office/cpa/gpt-6.3-astra"
    );

    // 6. Delete the first task
    let (code, deleted, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "delete",
            "--task-id",
            &task_id,
            "--db-path",
            &db_str,
            "--no-os-sync",
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(deleted["deleted"]["id"], task_id);

    let (code, list_after, _) = run_cli_raw(None, &["schedule", "list", "--db-path", &db_str]);
    assert_eq!(code, 0);
    assert_eq!(list_after["tasks"].as_array().map(Vec::len), Some(1));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo_223_cli_online_named_pipe_routes_schedule_management_to_live_desktop_core() {
    let dir = temp_test_dir("online-pipe");
    let db_path = dir.join("workbench.db");

    let (ws_id, caller_tid) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&dir.to_string_lossy(), now)
            .expect("create project");
        let origin = workbench_core::model::SubmitOrigin::user(None, 0);
        let (thr, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "普通会话上下文",
                HarnessKind::Agy,
                None,
                None,
                &origin,
                now,
            )
            .expect("create caller thread");
        (ws.id, thr.id)
    };

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(true)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false);
    let runtime = CoreRuntime::spawn_file(db_path.clone(), cfg);
    let pipe_name = runtime
        .control_pipe_name()
        .expect("control pipe started")
        .to_string();
    let cred = runtime
        .session_credentials()
        .issue(caller_tid, HarnessKind::Agy, None)
        .expect("issue session token");

    let recv_upserted = |expected_name: &str| {
        let dl = Instant::now() + Duration::from_secs(4);
        while Instant::now() < dl {
            if let Some(ev) = runtime.recv_event_timeout(Duration::from_millis(100))
                && let CoreEvent::ScheduledTaskUpserted { task, .. } = ev.event
                && task.name == expected_name
            {
                return task;
            }
        }
        panic!("timed out waiting for CoreEvent::ScheduledTaskUpserted({expected_name})");
    };

    // 1. Create over live Named Pipe (no --db-path!) -> desktop CoreRuntime immediately emits ScheduledTaskUpserted
    let (code, created, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &[
            "schedule",
            "create",
            "--workspace",
            &ws_id,
            "--name",
            "在线创建任务",
            "--prompt",
            "定时巡检代码质量",
            "--daily",
            "08:30",
            "--harness",
            "agy",
            "--model",
            "gemini-4-neon",
            "--fallback",
            "pi:office/cpa/gpt-6.3-astra:high",
        ],
    );
    assert_eq!(code, 0, "online create failed: {created}");
    assert_eq!(created["mode"], "live_desktop");
    let task_id = created["task"]["id"].as_str().expect("task id").to_string();
    let live_ev_task = recv_upserted("在线创建任务");
    assert_eq!(live_ev_task.id, task_id);
    assert_eq!(live_ev_task.fallback_models.len(), 1);

    // 2. List & Status & Update & Disable & Enable & Run & Delete over live Named Pipe
    let (code, list_out, _) = run_cli_raw(Some((&pipe_name, &cred.token)), &["schedule", "list"]);
    assert_eq!(code, 0);
    assert_eq!(list_out["mode"], "live_desktop");
    assert_eq!(list_out["tasks"].as_array().map(Vec::len), Some(1));

    let (code, upd_out, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &[
            "schedule",
            "update",
            "--task-id",
            &task_id,
            "--name",
            "在线已更新",
            "--clear-fallbacks",
        ],
    );
    assert_eq!(code, 0, "online update failed: {upd_out}");
    assert_eq!(upd_out["mode"], "live_desktop");
    let live_upd = recv_upserted("在线已更新");
    assert!(live_upd.fallback_models.is_empty());

    let (code, dis_out, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &["schedule", "disable", "--task-id", &task_id],
    );
    assert_eq!(code, 0);
    assert_eq!(dis_out["task"]["enabled"], false);

    let (code, en_out, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &["schedule", "enable", "--task-id", &task_id],
    );
    assert_eq!(code, 0);
    assert_eq!(en_out["task"]["enabled"], true);

    let (code, run_out, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &["schedule", "run", "--task-id", &task_id],
    );
    assert_eq!(code, 0, "online run failed: {run_out}");
    assert_eq!(run_out["mode"], "live_desktop");
    assert_eq!(run_out["run"]["trigger_source"], "cli_manual");

    let (code, del_out, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &["schedule", "delete", "--task-id", &task_id],
    );
    assert_eq!(code, 0);
    assert_eq!(del_out["deleted"]["id"], task_id);

    // Ensure runtime still responds cleanly to normal UI commands before shutdown.
    runtime
        .try_send(UiCommand::LoadInitialState {
            thread_page_size: 20,
        })
        .expect("send LoadInitialState");
    runtime.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

fn run_cli_unparsed(pipe_and_token: Option<(&str, &str)>, args: &[&str]) -> (i32, String, String) {
    let mut cmd = Command::new(CLI_BIN);
    cmd.args(args)
        .env("P4D_DISABLE_OS_SCHEDULER_SYNC", "1")
        .env_remove(ENV_P4D_CONTROL_PIPE)
        .env_remove(ENV_P4D_SESSION_TOKEN)
        .env_remove(ENV_P4D_PARENT_PID)
        .env_remove(ENV_SB_CONTROL_PIPE)
        .env_remove(ENV_SB_SESSION_TOKEN)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_PARENT_PID);
    if let Some((pipe, token)) = pipe_and_token {
        cmd.env(ENV_P4D_CONTROL_PIPE, pipe)
            .env(ENV_P4D_SESSION_TOKEN, token);
    }
    let output = cmd.output().expect("spawn p4d-cli");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).trim().to_string(),
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    )
}

#[cfg(windows)]
fn spawn_one_shot_mock_pipe(
    pipe_name: String,
    reply_bytes: Option<Vec<u8>>,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut c_void,
        ) -> *mut c_void;
        fn ConnectNamedPipe(h_named_pipe: *mut c_void, lp_overlapped: *mut c_void) -> i32;
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn FlushFileBuffers(h_file: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    let received = Arc::new(AtomicBool::new(false));
    let received_bg = Arc::clone(&received);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();

    let handle = std::thread::spawn(move || {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let h = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                5_000,
                null_mut(),
            )
        };
        assert!(
            !h.is_null() && h != INVALID_HANDLE_VALUE,
            "CreateNamedPipeW failed with Win32 error {}",
            unsafe { GetLastError() }
        );
        let _ = ready_tx.send(());

        let connected = unsafe { ConnectNamedPipe(h, null_mut()) };
        if connected != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED {
            let mut buf = [0u8; 4096];
            let mut read_n: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    h,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut read_n,
                    null_mut(),
                )
            };
            if ok != 0 && read_n > 0 {
                received_bg.store(true, Ordering::SeqCst);
            }
            if let Some(reply) = reply_bytes {
                let mut written: u32 = 0;
                unsafe {
                    let _ = WriteFile(
                        h,
                        reply.as_ptr().cast(),
                        reply.len() as u32,
                        &mut written,
                        null_mut(),
                    );
                    let _ = FlushFileBuffers(h);
                }
            }
            unsafe {
                let _ = DisconnectNamedPipe(h);
            }
        }
        unsafe {
            let _ = CloseHandle(h);
        }
    });

    ready_rx.recv().expect("mock pipe ready");
    (received, handle)
}

#[cfg(unix)]
fn spawn_one_shot_mock_pipe(
    pipe_name: String,
    reply_bytes: Option<Vec<u8>>,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let received = Arc::new(AtomicBool::new(false));
    let received_bg = Arc::clone(&received);
    let listener = UnixListener::bind(&pipe_name).expect("bind mock unix socket");

    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap_or(0) > 0 {
                received_bg.store(true, Ordering::SeqCst);
            }
            if let Some(reply) = reply_bytes {
                let _ = stream.write_all(&reply);
                let _ = stream.flush();
            }
        }
        let _ = std::fs::remove_file(&pipe_name);
    });

    (received, handle)
}

#[test]
fn r_223_cli_rejects_duplicate_task_id_on_create_and_duplicate_run_id_preserves_active_run() {
    let dir = temp_test_dir("r223-conflicts");
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("repo");
    std::fs::create_dir_all(&ws_dir).expect("create repo dir");
    let db_str = db_path.to_string_lossy().into_owned();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // 1. Offline P1-4: create with explicit --task-id succeeds once, second create returns exit 4 / 409
    let (code, first, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "create",
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--task-id",
            "sched-dup-offline",
            "--workspace",
            &ws_str,
            "--name",
            "原任务",
            "--prompt",
            "原提示词",
            "--daily",
            "09:00",
        ],
    );
    assert_eq!(code, 0, "first create failed: {first}");

    let (code, dup, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "create",
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--task-id",
            "sched-dup-offline",
            "--workspace",
            &ws_str,
            "--name",
            "覆盖尝试",
            "--prompt",
            "覆盖提示词",
            "--daily",
            "22:00",
        ],
    );
    assert_eq!(code, 4, "duplicate create must return exit 4: {dup}");
    assert_eq!(dup["ok"], false);
    assert_eq!(dup["status_code"], 409);
    assert_eq!(dup["error"], "already_exists");

    let (code, status, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "status",
            "--task-id",
            "sched-dup-offline",
            "--db-path",
            &db_str,
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(status["task"]["name"], "原任务");
    assert_eq!(status["task"]["prompt"], "原提示词");

    // 2. Offline headless P1-3: seed an active Running run owned by current live PID, then trigger
    // with the SAME --run-id -> must return exit 4 / 409 without mutating the running record!
    {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let now = unix_epoch_ms();
        db.record_scheduled_task_run_started(
            "sched-dup-offline",
            "run-dup-cli-1",
            None,
            "os_scheduler",
            None,
            now,
        )
        .expect("seed active run");
    }
    let (code, dup_trig, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "trigger",
            "--task-id",
            "sched-dup-offline",
            "--db-path",
            &db_str,
            "--run-id",
            "run-dup-cli-1",
            "--headless-only",
            "--force",
        ],
    );
    assert_eq!(code, 4, "duplicate --run-id trigger must return exit 4: {dup_trig}");
    assert_eq!(dup_trig["ok"], false);
    assert_eq!(dup_trig["status_code"], 409);
    assert_eq!(dup_trig["error"], "conflict");

    let (code, status_after, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "status",
            "--task-id",
            "sched-dup-offline",
            "--db-path",
            &db_str,
        ],
    );
    assert_eq!(code, 0);
    assert_eq!(status_after["task"]["last_run_status"], "running");
    assert_eq!(status_after["task"]["consecutive_failures"], 0);
    assert_eq!(status_after["runs"][0]["run_id"], "run-dup-cli-1");
    assert_eq!(status_after["runs"][0]["status"], "running");
    assert!(status_after["runs"][0]["error_summary"].is_null());

    // 3. Online Named Pipe P1-4: duplicate --task-id over live desktop pipe returns exit 4 / 409
    let (ws_id, caller_tid) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open db");
        let now = unix_epoch_ms();
        let ws = db.open_or_create_project(&ws_str, now).expect("project");
        let origin = workbench_core::model::SubmitOrigin::user(None, 0);
        let (thr, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "在线测试上下文",
                HarnessKind::Codex,
                None,
                None,
                &origin,
                now,
            )
            .expect("caller thread");
        (ws.id, thr.id)
    };
    let runtime = CoreRuntime::spawn_file(
        db_path.clone(),
        CoreRuntimeConfig::default()
            .with_control_pipe(true)
            .with_os_scheduler_sync(false)
            .with_publish_schedule_endpoint(false),
    );
    let pipe_name = runtime.control_pipe_name().expect("pipe").to_string();
    let cred = runtime
        .session_credentials()
        .issue(caller_tid, HarnessKind::Codex, None)
        .expect("token");

    let (code, online_dup, _) = run_cli_raw(
        Some((&pipe_name, &cred.token)),
        &[
            "schedule",
            "create",
            "--task-id",
            "sched-dup-offline",
            "--workspace",
            &ws_id,
            "--name",
            "在线覆盖尝试",
            "--prompt",
            "不应生效",
            "--daily",
            "10:00",
        ],
    );
    assert_eq!(code, 4, "online duplicate create must return exit 4: {online_dup}");
    assert_eq!(online_dup["status_code"], 409);
    assert_eq!(online_dup["error"], "already_exists");

    runtime.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r_223_cli_pipe_after_connect_failure_never_falls_back_to_offline() {
    use std::sync::atomic::Ordering;

    let dir = temp_test_dir("r223-pipe-boundary");
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("repo");
    std::fs::create_dir_all(&ws_dir).expect("create repo dir");
    let db_str = db_path.to_string_lossy().into_owned();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // Seed one task in SQLite so we can prove `schedule trigger` does NOT fall back to headless!
    let (code, created, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "create",
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--task-id",
            "sched-pipe-guard",
            "--workspace",
            &ws_str,
            "--name",
            "管道边界测试",
            "--prompt",
            "检查防重发",
            "--daily",
            "09:00",
        ],
    );
    assert_eq!(code, 0, "seed task failed: {created}");

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());

    // Case 1: Mock pipe accepts connection, reads `schedule_run`, and drops WITHOUT replying!
    // `p4d-cli schedule run` MUST exit non-zero and NEVER fall back to offline headless run.
    #[cfg(windows)]
    let pipe_drop = format!(r"\\.\pipe\p4d-r223-drop-{}-{nanos}", std::process::id());
    #[cfg(unix)]
    let pipe_drop = dir.join("mock-drop.sock").to_string_lossy().into_owned();

    let (received_drop, server_drop) = spawn_one_shot_mock_pipe(pipe_drop.clone(), None);
    let (code, stdout, stderr) = run_cli_unparsed(
        Some((&pipe_drop, "mock-token")),
        &["schedule", "run", "--task-id", "sched-pipe-guard"],
    );
    server_drop.join().expect("join drop mock pipe");
    assert!(
        received_drop.load(Ordering::SeqCst),
        "mock pipe must have accepted connection and received request"
    );
    assert_ne!(
        code, 0,
        "after-connect pipe drop must fail instead of falling back offline (stdout={stdout}, stderr={stderr})"
    );
    assert!(
        stderr.contains("closed before sending a response") || stderr.contains("control"),
        "expected pipe after-connect diagnostic on stderr, got: {stderr}"
    );

    // Case 2: Mock pipe accepts `schedule_trigger`, reads request, and returns corrupted non-JSON!
    // `p4d-cli schedule trigger` MUST exit non-zero and NOT run headless Tier 2 against `--db-path`.
    // Note: `schedule trigger` resolves its online endpoint from `--pipe`/`--token` (or
    // `schedule-endpoint.json` beside `--db-path`), so pass `--pipe`/`--token` explicitly.
    #[cfg(windows)]
    let pipe_corrupt = format!(r"\\.\pipe\p4d-r223-corrupt-{}-{nanos}", std::process::id());
    #[cfg(unix)]
    let pipe_corrupt = dir.join("mock-corrupt.sock").to_string_lossy().into_owned();

    let (received_corrupt, server_corrupt) =
        spawn_one_shot_mock_pipe(pipe_corrupt.clone(), Some(b"not-valid-json\n".to_vec()));
    let (code, stdout, stderr) = run_cli_unparsed(
        None,
        &[
            "--pipe",
            &pipe_corrupt,
            "--token",
            "mock-token",
            "schedule",
            "trigger",
            "--task-id",
            "sched-pipe-guard",
            "--db-path",
            &db_str,
            "--force",
        ],
    );
    server_corrupt.join().expect("join corrupt mock pipe");
    assert!(
        received_corrupt.load(Ordering::SeqCst),
        "mock pipe must have accepted connection and received trigger request"
    );
    assert_ne!(
        code, 0,
        "corrupted pipe reply must fail instead of falling back to headless trigger (stdout={stdout}, stderr={stderr})"
    );
    assert!(
        stderr.contains("invalid JSON response"),
        "expected invalid JSON reply error on stderr, got: {stderr}"
    );

    // Verify ZERO runs were created in SQLite (no offline double-dispatch occurred!)
    let db = WorkbenchDb::open(&db_path).expect("open db");
    let runs = db
        .list_scheduled_task_runs("sched-pipe-guard", 10)
        .expect("list runs");
    assert!(
        runs.is_empty(),
        "expected 0 offline fallback runs after post-connect pipe error, found {runs:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r_223_cli_formatter_update_resets_model_thinking_permission_fallbacks_and_enabled() {
    let dir = temp_test_dir("r223-update-reset");
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("repo");
    std::fs::create_dir_all(&ws_dir).expect("create repo dir");
    let db_str = db_path.to_string_lossy().into_owned();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // 1. Create a disabled task with model, thinking, permission, and fallback populated.
    let (code, created, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "create",
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--workspace",
            &ws_str,
            "--name",
            "满配暂停任务",
            "--prompt",
            "旧提示词",
            "--daily",
            "09:00",
            "--harness",
            "agy",
            "--model",
            "gemini-4-neon",
            "--thinking",
            "high",
            "--permission",
            "plan",
            "--fallback",
            "pi:office/cpa/gpt-6.3-astra:max",
            "--disabled",
        ],
    );
    assert_eq!(code, 0, "create failed: {created}");
    let task_id = created["task"]["id"].as_str().expect("task_id").to_string();
    let ws_id = created["task"]["workspace_id"]
        .as_str()
        .expect("workspace_id")
        .to_string();
    assert_eq!(created["task"]["enabled"], false);
    assert_eq!(created["task"]["model_id"], "gemini-4-neon");
    assert_eq!(created["task"]["thinking_level"], "High");
    assert_eq!(created["task"]["permission_mode"], "plan");
    assert_eq!(
        created["task"]["fallback_models"].as_array().map(Vec::len),
        Some(1)
    );

    // 2. Generate `schedule update` CLI via `format_scheduled_task_cli_command_with_tz` clearing
    // model/thinking/permission/fallbacks and re-enabling the task.
    let tz = local_tz_offset_minutes_at(unix_epoch_ms());
    let reset_draft = ScheduledTaskDraft {
        id: Some(task_id.clone()),
        workspace_id: ws_id,
        name: "已重置并启用".into(),
        prompt: "新提示词".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        fallback_models: Vec::new(),
        fallback_triggers: Vec::new(),
        spec: ScheduleSpec::Daily { hour: 10, minute: 30 },
        enabled: true,
    };
    let generated = format_scheduled_task_cli_command_with_tz(
        &reset_draft,
        Some(&task_id),
        CliShellKind::Bash,
        tz,
    );
    assert!(generated.contains("--clear-model"));
    assert!(generated.contains("--clear-thinking"));
    assert!(generated.contains("--clear-permission"));
    assert!(generated.contains("--clear-fallbacks"));
    assert!(generated.contains("--enabled"));

    let mut words = split_bash_words(&generated);
    assert_eq!(words.remove(0), "p4d-cli");
    words.push("--db-path".into());
    words.push(db_str.clone());
    words.push("--no-os-sync".into());
    let arg_refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let (code, updated, _) = run_cli_raw(None, &arg_refs);
    assert_eq!(code, 0, "generated update failed: {generated}\nresp={updated}");
    assert_eq!(updated["task"]["name"], "已重置并启用");
    assert_eq!(updated["task"]["prompt"], "新提示词");
    assert_eq!(updated["task"]["harness"], "Codex");
    assert_eq!(updated["task"]["enabled"], true);
    assert!(updated["task"]["model_id"].is_null());
    assert!(updated["task"]["thinking_level"].is_null());
    assert!(updated["task"]["permission_mode"].is_null());
    assert_eq!(
        updated["task"]["fallback_models"].as_array().map(Vec::len),
        Some(0)
    );
    assert!(updated["task"]["next_run_at_ms"].is_i64());

    // 3. R-223 round-2 observation: restoring default 4 fallback triggers from a subset via
    // `format_scheduled_task_cli_command_with_tz` in `update` mode MUST emit `--fallback-on` so
    // the previous subset (`rate_limit`) is NOT inherited!
    let (code, subset_upd, _) = run_cli_raw(
        None,
        &[
            "schedule",
            "update",
            "--task-id",
            &task_id,
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--fallback",
            "pi:office/cpa/gpt-6.3-astra:max",
            "--fallback-on",
            "rate_limit",
        ],
    );
    assert_eq!(code, 0, "subset update failed: {subset_upd}");
    assert_eq!(
        subset_upd["task"]["fallback_triggers"].as_array().map(Vec::len),
        Some(1)
    );

    let restore_defaults_draft = ScheduledTaskDraft {
        id: Some(task_id.clone()),
        workspace_id: reset_draft.workspace_id,
        name: "恢复默认四项触发条件".into(),
        prompt: "检查触发恢复".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        fallback_models: vec![ScheduledTaskFallbackTarget {
            harness: HarnessKind::Pi,
            model_id: Some("office/cpa/gpt-6.3-astra".into()),
            thinking_level: Some(ThinkingLevel::Max),
        }],
        fallback_triggers: vec![
            ScheduledTaskFallbackTrigger::RateLimit,
            ScheduledTaskFallbackTrigger::QuotaExhausted,
            ScheduledTaskFallbackTrigger::Unavailable,
            ScheduledTaskFallbackTrigger::StartupTimeout,
        ],
        spec: ScheduleSpec::Daily { hour: 10, minute: 30 },
        enabled: true,
    };
    let restore_cmd = format_scheduled_task_cli_command_with_tz(
        &restore_defaults_draft,
        Some(&task_id),
        CliShellKind::Bash,
        tz,
    );
    assert!(
        restore_cmd.contains("--fallback-on 'rate_limit,quota_exhausted,unavailable,startup_timeout'"),
        "update formatter must explicitly emit default 4 triggers: {restore_cmd}"
    );
    let mut restore_words = split_bash_words(&restore_cmd);
    assert_eq!(restore_words.remove(0), "p4d-cli");
    restore_words.push("--db-path".into());
    restore_words.push(db_str.clone());
    restore_words.push("--no-os-sync".into());
    let restore_refs: Vec<&str> = restore_words.iter().map(String::as_str).collect();
    let (code, restored, _) = run_cli_raw(None, &restore_refs);
    assert_eq!(code, 0, "restore defaults update failed: {restored}");
    assert_eq!(
        restored["task"]["fallback_triggers"].as_array().map(Vec::len),
        Some(4),
        "default 4 triggers must overwrite prior 1-item subset: {restored}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r_223_r2_cli_concurrent_create_same_task_id_exactly_one_wins() {
    let dir = temp_test_dir("r223-concurrent-cli");
    let db_path = dir.join("workbench.db");
    let ws_dir = dir.join("repo");
    std::fs::create_dir_all(&ws_dir).expect("create repo dir");
    let db_str = db_path.to_string_lossy().into_owned();
    let ws_str = ws_dir.to_string_lossy().into_owned();

    // Pre-initialize schema + workspace row so both CLI processes race directly on
    // `INSERT INTO scheduled_tasks` rather than schema bootstrap.
    {
        let mut db = WorkbenchDb::open(&db_path).expect("init db");
        let now = unix_epoch_ms();
        db.open_or_create_project(&ws_str, now).expect("seed workspace");
    }

    let spawn_create = |label: &str| {
        let mut cmd = Command::new(CLI_BIN);
        cmd.args([
            "schedule",
            "create",
            "--db-path",
            &db_str,
            "--no-os-sync",
            "--task-id",
            "sched-cli-race-1",
            "--workspace",
            &ws_str,
            "--name",
            &format!("并发任务-{label}"),
            "--prompt",
            &format!("并发提示词-{label}"),
            "--daily",
            "09:00",
        ])
        .env("P4D_DISABLE_OS_SCHEDULER_SYNC", "1")
        .env_remove(ENV_P4D_CONTROL_PIPE)
        .env_remove(ENV_P4D_SESSION_TOKEN)
        .env_remove(ENV_P4D_PARENT_PID)
        .env_remove(ENV_SB_CONTROL_PIPE)
        .env_remove(ENV_SB_SESSION_TOKEN)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_PARENT_PID)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
        cmd.spawn().expect("spawn concurrent p4d-cli create")
    };

    // Launch both processes concurrently before awaiting either.
    let child_a = spawn_create("A");
    let child_b = spawn_create("B");
    let out_a = child_a.wait_with_output().expect("wait A");
    let out_b = child_b.wait_with_output().expect("wait B");

    let parse_res = |label: &str, out: std::process::Output| {
        let code = out.status.code().unwrap_or(-1);
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let body: Value = serde_json::from_str(&stdout).unwrap_or_else(|err| {
            panic!("process {label} non-JSON stdout (exit={code}): {err}\nstdout={stdout}\nstderr={stderr}")
        });
        (label.to_string(), code, body)
    };
    let results = [parse_res("A", out_a), parse_res("B", out_b)];

    let winners: Vec<_> = results.iter().filter(|(_, code, _)| *code == 0).collect();
    let conflicts: Vec<_> = results.iter().filter(|(_, code, _)| *code == 4).collect();
    assert_eq!(
        winners.len(),
        1,
        "expected exactly 1 winning create, got results: {results:?}"
    );
    assert_eq!(
        conflicts.len(),
        1,
        "expected exactly 1 conflicting create (exit 4), got results: {results:?}"
    );
    assert_eq!(conflicts[0].2["ok"], false);
    assert_eq!(conflicts[0].2["status_code"], 409);
    assert_eq!(conflicts[0].2["error"], "already_exists");

    // Verify persisted task matches winning process verbatim (zero overwrite!)
    let winner_label = &winners[0].0;
    let db = WorkbenchDb::open(&db_path).expect("verify db");
    let persisted = db
        .get_scheduled_task("sched-cli-race-1")
        .expect("read task")
        .expect("task exists");
    assert_eq!(persisted.name, format!("并发任务-{winner_label}"));
    assert_eq!(persisted.prompt, format!("并发提示词-{winner_label}"));

    let _ = std::fs::remove_dir_all(&dir);
}
