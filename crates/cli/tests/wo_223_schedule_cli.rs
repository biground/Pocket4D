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
