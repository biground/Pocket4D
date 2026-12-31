//! Control & system-scheduled-task trigger CLI (`p4d-cli`).
//!
//! - For interactive Harness sub-agent control (`delegate` / `thread`), exchanges newline-delimited
//!   JSON over the local Named Pipe or Unix domain socket using the session bearer token.
//! - For OS-triggered scheduled tasks (`schedule trigger|list|status|sync`), connects to a running
//!   desktop `p4d` instance via `schedule-endpoint.json` when available, and automatically falls
//!   back to headless standalone `CoreRuntime` execution when the desktop app is closed (`WO-159`).

use std::fmt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

const ENV_CONTROL_PIPE: &str = "P4D_CONTROL_PIPE";
const ENV_SESSION_TOKEN: &str = "P4D_SESSION_TOKEN";
const ENV_PARENT_PID: &str = "P4D_PARENT_PID";

const LEGACY_SB_ENV_CONTROL_PIPE: &str = "SB_CONTROL_PIPE";
const LEGACY_SB_ENV_SESSION_TOKEN: &str = "SB_SESSION_TOKEN";
const LEGACY_SB_ENV_PARENT_PID: &str = "SB_PARENT_PID";

const LEGACY_ENV_CONTROL_PIPE: &str = "WORKBENCH_CONTROL_PIPE";
const LEGACY_ENV_SESSION_TOKEN: &str = "WORKBENCH_SESSION_TOKEN";
const LEGACY_ENV_PARENT_PID: &str = "WORKBENCH_PARENT_PID";

const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 5_000;
const EXIT_OK: u8 = 0;
const EXIT_ERROR: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_AUTH: u8 = 3;
const EXIT_NOT_FOUND_OR_CONFLICT: u8 = 4;

const WATCH_TIMEOUT_DEPRECATION_WARNING: &str = "watch timeout flag (--watch-timeout-ms / --ttl-ms) is deprecated and ignored; watches are now lifecycle-bound until the target reaches a terminal state.";

static AUTO_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Json,
    Compact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ScheduleCliAction {
    Create {
        prompt: String,
        workspace: String,
        name: Option<String>,
        task_id: Option<String>,
        spec: workbench_core::schedule::ScheduleSpec,
        harness: workbench_core::model::HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<workbench_core::model::ThinkingLevel>,
        permission_mode: Option<String>,
        fallback_models: Vec<workbench_core::schedule::ScheduledTaskFallbackTarget>,
        fallback_triggers: Vec<workbench_core::schedule::ScheduledTaskFallbackTrigger>,
        enabled: bool,
        db_path: Option<PathBuf>,
        no_os_sync: bool,
    },
    Update {
        task_id: String,
        prompt: Option<String>,
        workspace: Option<String>,
        name: Option<String>,
        spec: Option<workbench_core::schedule::ScheduleSpec>,
        harness: Option<workbench_core::model::HarnessKind>,
        model_id: Option<String>,
        clear_model: bool,
        thinking_level: Option<workbench_core::model::ThinkingLevel>,
        clear_thinking: bool,
        permission_mode: Option<String>,
        clear_permission: bool,
        fallback_models: Option<Vec<workbench_core::schedule::ScheduledTaskFallbackTarget>>,
        clear_fallbacks: bool,
        fallback_triggers: Option<Vec<workbench_core::schedule::ScheduledTaskFallbackTrigger>>,
        enabled: Option<bool>,
        db_path: Option<PathBuf>,
        no_os_sync: bool,
    },
    Enable {
        task_id: String,
        db_path: Option<PathBuf>,
        no_os_sync: bool,
    },
    Disable {
        task_id: String,
        db_path: Option<PathBuf>,
        no_os_sync: bool,
    },
    Delete {
        task_id: String,
        db_path: Option<PathBuf>,
        no_os_sync: bool,
    },
    Run {
        task_id: String,
        db_path: Option<PathBuf>,
        run_id: Option<String>,
        headless_only: bool,
        wait_timeout_secs: u64,
    },
    Trigger {
        task_id: String,
        db_path: Option<PathBuf>,
        run_id: Option<String>,
        force: bool,
        headless_only: bool,
        wait_timeout_secs: u64,
    },
    List {
        db_path: Option<PathBuf>,
    },
    Status {
        task_id: String,
        db_path: Option<PathBuf>,
    },
    Sync {
        db_path: Option<PathBuf>,
        dry_run: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
enum CliAction {
    Help,
    SubcommandHelp(String),
    Version,
    Command {
        command_name: &'static str,
        request_id: Option<String>,
        args: Map<String, Value>,
    },
    Schedule(ScheduleCliAction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedInvocation {
    pipe: Option<String>,
    token: Option<String>,
    format: OutputFormat,
    watch_parent_pid: Option<u32>,
    timeout_ms: u64,
    warnings: Vec<&'static str>,
    action: CliAction,
}

#[derive(Debug, Clone, Serialize)]
struct PipeRequestFrame {
    token: String,
    command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<String>,
    args: Value,
    client_schema_version: i64,
}

#[derive(Debug, Clone, Deserialize)]
struct PipeResponseFrame {
    ok: bool,
    status_code: u16,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliError {
    exit_code: u8,
    message: String,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_USAGE,
            message: message.into(),
        }
    }

    fn runtime(exit_code: u8, message: impl Into<String>) -> Self {
        Self {
            exit_code,
            message: message.into(),
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    match run(&raw_args) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("p4d-cli error: {err}");
            ExitCode::from(err.exit_code)
        }
    }
}

fn run(raw_args: &[String]) -> Result<u8, CliError> {
    let parsed = parse_args(raw_args)?;
    for warning in &parsed.warnings {
        eprintln!("p4d-cli warning: {warning}");
    }

    match parsed.action {
        CliAction::Help => {
            print_usage();
            Ok(EXIT_OK)
        }
        CliAction::SubcommandHelp(text) => {
            println!("{text}");
            Ok(EXIT_OK)
        }
        CliAction::Version => {
            println!("p4d-cli {}", env!("CARGO_PKG_VERSION"));
            Ok(EXIT_OK)
        }
        CliAction::Schedule(schedule_action) => run_schedule_action(
            schedule_action,
            parsed.pipe,
            parsed.token,
            parsed.format,
            parsed.timeout_ms,
        ),
        CliAction::Command {
            command_name,
            request_id,
            args,
        } => {
            // M4-05: Arm parent exit watchdog before blocking control I/O.
            let watch_pid = parsed.watch_parent_pid.or_else(env_parent_pid);
            if let Some(pid) = watch_pid
                && pid != 0
                && pid != std::process::id()
            {
                arm_parent_exit_watchdog(pid)?;
            }

            let pipe_name = parsed
                .pipe
                .or_else(|| {
                    non_empty_env_with_fallbacks(
                        ENV_CONTROL_PIPE,
                        LEGACY_SB_ENV_CONTROL_PIPE,
                        LEGACY_ENV_CONTROL_PIPE,
                    )
                })
                .ok_or_else(|| {
                    CliError::usage(format!(
                        "missing control pipe name (pass --pipe or set {ENV_CONTROL_PIPE})"
                    ))
                })?;
            let token = parsed
                .token
                .or_else(|| {
                    non_empty_env_with_fallbacks(
                        ENV_SESSION_TOKEN,
                        LEGACY_SB_ENV_SESSION_TOKEN,
                        LEGACY_ENV_SESSION_TOKEN,
                    )
                })
                .unwrap_or_default();

            let req = PipeRequestFrame {
                token,
                command: command_name,
                request_id,
                args: Value::Object(args),
                client_schema_version: workbench_core::store::schema::CURRENT_SCHEMA_VERSION,
            };
            let encoded = serde_json::to_string(&req)
                .map_err(|err| CliError::runtime(EXIT_ERROR, format!("serialize request: {err}")))?;
            let raw_reply = send_pipe_line(
                &pipe_name,
                &encoded,
                Duration::from_millis(parsed.timeout_ms),
            )?;
            let resp: PipeResponseFrame = serde_json::from_str(raw_reply.trim()).map_err(|err| {
                CliError::runtime(
                    EXIT_ERROR,
                    format!("invalid JSON response from control pipe: {err}"),
                )
            })?;

            emit_response(&resp, parsed.format)?;
            if resp.ok {
                Ok(EXIT_OK)
            } else {
                if let Some(msg) = resp.message.as_deref() {
                    eprintln!("status {}: {msg}", resp.status_code);
                } else if let Some(err) = resp.error.as_deref() {
                    eprintln!("status {}: {err}", resp.status_code);
                }
                Ok(exit_code_for_status(resp.status_code))
            }
        }
    }
}

fn exit_code_for_status(status_code: u16) -> u8 {
    match status_code {
        401 | 403 => EXIT_AUTH,
        404 | 409 => EXIT_NOT_FOUND_OR_CONFLICT,
        400 => EXIT_USAGE,
        _ => EXIT_ERROR,
    }
}

fn emit_json_value(payload: &Value, format: OutputFormat) -> Result<(), CliError> {
    let rendered = match format {
        OutputFormat::Json => serde_json::to_string_pretty(payload),
        OutputFormat::Compact => serde_json::to_string(payload),
    }
    .map_err(|err| CliError::runtime(EXIT_ERROR, format!("format JSON output: {err}")))?;
    println!("{rendered}");
    Ok(())
}

/// Resolves a live online desktop schedule endpoint and enforces bidirectional schema version
/// pre-checking (`WO-160`, `R3-P1-06`, `R4-P1-05`).
///
/// Distinguishes:
/// - `Ok(None)`: no live desktop endpoint detected (safe to run offline / headless).
/// - `Ok(Some((pipe, token)))`: live compatible v23 desktop endpoint verified.
/// - `Err(CliError)`: incompatible legacy/future desktop instance detected -> MUST abort
///   immediately without sending business writes or falling back to offline/headless execution.
fn resolve_online_schedule_endpoint(
    pipe_override: Option<&str>,
    token_override: Option<&str>,
    db_path_override: Option<&std::path::Path>,
) -> Result<Option<(String, String)>, CliError> {
    let expected_schema = workbench_core::store::schema::CURRENT_SCHEMA_VERSION;
    let check_db = db_path_override
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(workbench_core::store::default_workbench_db_path);
    let ep_path = workbench_core::schedule::schedule_endpoint_path_for_db(&check_db);
    let live_ep = workbench_core::schedule::read_live_schedule_endpoint_file(&ep_path);

    // When `--db-path` explicitly targets a non-default database, do NOT let an unrelated ambient
    // `P4D_CONTROL_PIPE` from a parent session hijack or bypass that DB's `schedule-endpoint.json`
    // version check. Explicit `--pipe` / `--token` overrides still apply and are verified against
    // `live_ep` when they reference the same pipe.
    let allow_ambient_env = db_path_override.is_none();
    let pipe = pipe_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            allow_ambient_env
                .then(|| {
                    non_empty_env_with_fallbacks(
                        ENV_CONTROL_PIPE,
                        LEGACY_SB_ENV_CONTROL_PIPE,
                        LEGACY_ENV_CONTROL_PIPE,
                    )
                })
                .flatten()
        });
    let token = token_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            allow_ambient_env
                .then(|| {
                    non_empty_env_with_fallbacks(
                        ENV_SESSION_TOKEN,
                        LEGACY_SB_ENV_SESSION_TOKEN,
                        LEGACY_ENV_SESSION_TOKEN,
                    )
                })
                .flatten()
        });

    // If an explicit pipe matches a live sibling schedule-endpoint.json whose schema_version is
    // missing (legacy v22) or mismatched, reject before sending any business request.
    if let (Some(p), Some(t)) = (pipe, token) {
        if let Some(ref ep) = live_ep
            && ep.pipe_name == p
            && ep.schema_version != Some(expected_schema)
        {
            return Err(CliError::runtime(
                EXIT_ERROR,
                format!(
                    "schema_version_mismatch: live Pocket4D desktop (pid {}) reports schema_version {:?}, expected v{expected_schema}; refusing online write or offline fallback",
                    ep.pid, ep.schema_version
                ),
            ));
        }
        return Ok(Some((p, t)));
    }

    let Some(ep) = live_ep else {
        return Ok(None);
    };
    if ep.schema_version != Some(expected_schema) {
        return Err(CliError::runtime(
            EXIT_ERROR,
            format!(
                "schema_version_mismatch: live Pocket4D desktop (pid {}) reports schema_version {:?}, expected v{expected_schema}; please upgrade Desktop before running p4d-cli (refusing offline fallback)",
                ep.pid, ep.schema_version
            ),
        ));
    }
    Ok(Some((ep.pipe_name, ep.token)))
}

fn try_send_online_schedule_command(
    pipe_override: Option<&str>,
    token_override: Option<&str>,
    db_path_override: Option<&std::path::Path>,
    command: &'static str,
    args: Value,
    format: OutputFormat,
    connect_timeout_ms: u64,
) -> Result<Option<u8>, CliError> {
    let Some((pipe_name, token)) =
        resolve_online_schedule_endpoint(pipe_override, token_override, db_path_override)?
    else {
        return Ok(None);
    };
    let req = PipeRequestFrame {
        token,
        command,
        request_id: None,
        args,
        client_schema_version: workbench_core::store::schema::CURRENT_SCHEMA_VERSION,
    };
    let encoded = serde_json::to_string(&req)
        .map_err(|err| CliError::runtime(EXIT_ERROR, format!("serialize control request: {err}")))?;
    // R-223 Obs-5: Only fall back to offline SQLite when connecting to the desktop control pipe
    // fails (e.g. desktop app is not running). Once connected / sent, any write/read/timeout or
    // malformed response (or HTTP 426 schema mismatch) MUST surface as an error to avoid duplicate
    // or mismatched offline execution.
    let raw_reply = match send_pipe_line_classified(
        &pipe_name,
        &encoded,
        Duration::from_millis(connect_timeout_ms.min(5_000)),
    ) {
        Ok(reply) => reply,
        Err(PipeRoundtripError::ConnectFailed(_)) => return Ok(None),
        Err(PipeRoundtripError::AfterConnect(err)) => return Err(err),
    };
    let resp: PipeResponseFrame = serde_json::from_str(raw_reply.trim()).map_err(|err| {
        CliError::runtime(
            EXIT_ERROR,
            format!("invalid JSON response from online control pipe '{pipe_name}': {err}"),
        )
    })?;
    if resp.status_code == 426 {
        emit_response(&resp, format)?;
        return Err(CliError::runtime(
            EXIT_ERROR,
            resp.message
                .unwrap_or_else(|| "schema_version_mismatch (HTTP 426)".to_string()),
        ));
    }
    emit_response(&resp, format)?;
    Ok(Some(if resp.ok {
        EXIT_OK
    } else {
        exit_code_for_status(resp.status_code)
    }))
}

fn should_skip_offline_os_sync(no_os_sync: bool) -> bool {
    no_os_sync
        || std::env::var("P4D_DISABLE_OS_SCHEDULER_SYNC")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes"
                )
            })
}

fn sync_single_task_offline(
    db: &mut workbench_core::store::WorkbenchDb,
    db_path: &std::path::Path,
    task_id: &str,
    no_os_sync: bool,
    now: i64,
) {
    use workbench_core::control::discover_workbench_cli_binary;
    use workbench_core::schedule::{
        NoopOsSchedulerDriver, OsSchedulerContext, OsSchedulerDriver, OsSyncState,
        SystemOsSchedulerDriver,
    };

    let Ok(Some(task)) = db.get_scheduled_task(task_id) else {
        return;
    };
    let driver: Box<dyn OsSchedulerDriver> = if should_skip_offline_os_sync(no_os_sync) {
        Box::new(NoopOsSchedulerDriver)
    } else {
        Box::new(SystemOsSchedulerDriver)
    };
    let backend = driver.kind();
    let cli_path = std::env::current_exe()
        .ok()
        .or_else(discover_workbench_cli_binary)
        .unwrap_or_else(|| PathBuf::from("p4d-cli"));
    let ctx = OsSchedulerContext::for_db(cli_path, db_path.to_path_buf(), now);

    if !task.enabled {
        match driver.remove(&task.id, task.os_scheduler_task_id.as_deref(), &ctx) {
            Ok(()) => {
                let _ = db.update_scheduled_task_os_sync(
                    &task.id,
                    backend,
                    None,
                    OsSyncState::Disabled,
                    None,
                    now,
                );
            }
            Err(err) => {
                let _ = db.update_scheduled_task_os_sync(
                    &task.id,
                    backend,
                    task.os_scheduler_task_id.as_deref(),
                    OsSyncState::Error,
                    Some(&err),
                    now,
                );
            }
        }
        return;
    }

    match driver.register_or_update(&task, &ctx) {
        Ok(os_task_id) => {
            let _ = db.update_scheduled_task_os_sync(
                &task.id,
                backend,
                Some(&os_task_id),
                OsSyncState::Synced,
                None,
                now,
            );
        }
        Err(err) => {
            let _ = db.update_scheduled_task_os_sync(
                &task.id,
                backend,
                task.os_scheduler_task_id.as_deref(),
                OsSyncState::Error,
                Some(&err),
                now,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn set_schedule_enabled_action(
    task_id: String,
    enable: bool,
    db_path: Option<PathBuf>,
    no_os_sync: bool,
    pipe_override: Option<&str>,
    token_override: Option<&str>,
    format: OutputFormat,
    connect_timeout_ms: u64,
) -> Result<u8, CliError> {
    use workbench_core::schedule::{
        compute_next_run_at_ms, local_tz_offset_minutes_at, validate_schedule_spec_for_save,
    };
    use workbench_core::store::{WorkbenchDb, default_workbench_db_path, unix_epoch_ms};

    if db_path.is_none()
        && let Some(code) = try_send_online_schedule_command(
            pipe_override,
            token_override,
            None,
            if enable {
                "schedule_enable"
            } else {
                "schedule_disable"
            },
            json!({ "task_id": task_id }),
            format,
            connect_timeout_ms,
        )?
    {
        return Ok(code);
    }

    let db_path = db_path.unwrap_or_else(default_workbench_db_path);
    let mut db = WorkbenchDb::open(&db_path).map_err(|err| {
        CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
    })?;
    let now = unix_epoch_ms();
    let tz = local_tz_offset_minutes_at(now);
    let Some(existing) = db
        .get_scheduled_task(&task_id)
        .map_err(|err| CliError::runtime(EXIT_ERROR, format!("get scheduled task: {err}")))?
    else {
        emit_json_value(
            &json!({
                "ok": false,
                "mode": "offline",
                "status_code": 404,
                "error": "not_found",
                "message": format!("scheduled task '{task_id}' not found"),
            }),
            format,
        )?;
        return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
    };
    if enable
        && let Err(msg) = validate_schedule_spec_for_save(&existing.spec, now, tz)
    {
        emit_json_value(
            &json!({
                "ok": false,
                "mode": "offline",
                "status_code": 400,
                "error": "invalid_schedule_spec",
                "message": msg,
            }),
            format,
        )?;
        return Ok(EXIT_USAGE);
    }
    let next_run = if enable {
        compute_next_run_at_ms(&existing.spec, now, existing.last_run_at_ms, tz)
    } else {
        None
    };
    db.set_scheduled_task_enabled(&task_id, enable, next_run, now)
        .map_err(|err| {
            CliError::runtime(EXIT_ERROR, format!("set scheduled task enabled: {err}"))
        })?;
    sync_single_task_offline(&mut db, &db_path, &task_id, no_os_sync, now);
    let latest = db.get_scheduled_task(&task_id).ok().flatten();
    emit_json_value(
        &json!({ "ok": true, "mode": "offline", "db_path": db_path, "task": latest }),
        format,
    )?;
    Ok(EXIT_OK)
}

#[allow(clippy::too_many_arguments)]
fn run_headless_schedule_trigger(
    task_id: String,
    db_path: PathBuf,
    run_id: Option<String>,
    trigger_source: &str,
    force: bool,
    headless_only: bool,
    wait_timeout_secs: u64,
    format: OutputFormat,
) -> Result<u8, CliError> {
    use workbench_core::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig};
    use workbench_core::control::{
        ControlRequest, ControlResponse, DEFAULT_CONTROL_CALL_TIMEOUT, SessionControlCommand,
        discover_workbench_cli_binary,
    };
    use workbench_core::model::HarnessKind;
    use workbench_core::schedule::{
        OsSchedulerContext, SYSTEM_SCHEDULER_PRINCIPAL, SYSTEM_SCHEDULER_THREAD_ID,
        ScheduledRunStatus, SystemOsSchedulerDriver, compute_next_run_at_ms,
        local_tz_offset_minutes_at, rearm_triggered_task_with_driver,
    };
    use workbench_core::store::{WorkbenchDb, unix_epoch_ms};

    {
        let db = WorkbenchDb::open(&db_path).map_err(|err| {
            CliError::runtime(
                EXIT_ERROR,
                format!("open db '{}' for headless schedule trigger: {err}", db_path.display()),
            )
        })?;
        let Some(task) = db.get_scheduled_task(&task_id).map_err(|err| {
            CliError::runtime(EXIT_ERROR, format!("read scheduled task: {err}"))
        })? else {
            emit_json_value(
                &json!({
                    "ok": false,
                    "mode": "headless",
                    "error": "not_found",
                    "message": format!("scheduled task '{task_id}' not found"),
                }),
                format,
            )?;
            return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
        };
        if !task.enabled && !force {
            emit_json_value(
                &json!({
                    "ok": true,
                    "mode": "headless",
                    "skipped": true,
                    "message": format!("scheduled task '{}' is disabled", task.name),
                }),
                format,
            )?;
            return Ok(EXIT_OK);
        }
        // R-223 P1-3: Fast-reject duplicate `--run-id` before spawning CoreRuntime so an active
        // or completed run record is never mutated.
        if let Some(ref explicit_run_id) = run_id
            && let Some(existing_run) = db
                .get_scheduled_task_run(explicit_run_id)
                .map_err(|err| {
                    CliError::runtime(EXIT_ERROR, format!("read scheduled task run: {err}"))
                })?
        {
            emit_json_value(
                &json!({
                    "ok": false,
                    "mode": "headless",
                    "status_code": 409,
                    "error": "conflict",
                    "message": format!(
                        "scheduled task run '{}' already exists (task {}, status {})",
                        explicit_run_id,
                        existing_run.task_id,
                        existing_run.status.code()
                    ),
                }),
                format,
            )?;
            return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
        }
    }

    let trigger_args = json!({
        "task_id": task_id,
        "run_id": run_id,
        "trigger_source": trigger_source,
        "force": force,
    });

    let runtime_cfg = CoreRuntimeConfig::default()
        .with_codex_auto(None)
        .with_pi_auto(None)
        .with_agy_auto(None)
        .with_opencode_auto(None)
        .with_qwen_auto(None)
        .with_kilo_auto(None)
        .with_omp_auto(None)
        .with_cline_auto(None)
        .with_control_pipe(true)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false);
    let runtime = CoreRuntime::spawn_file(db_path.clone(), runtime_cfg);
    let reply = runtime
        .control()
        .call(
            ControlRequest::ExecuteSessionTool {
                caller_thread_id: SYSTEM_SCHEDULER_THREAD_ID.to_string(),
                harness: HarnessKind::Codex,
                caller_principal: SYSTEM_SCHEDULER_PRINCIPAL.to_string(),
                command: SessionControlCommand::ScheduleTrigger,
                arguments: trigger_args,
            },
            DEFAULT_CONTROL_CALL_TIMEOUT,
        )
        .map_err(|err| {
            runtime.shutdown_sync();
            CliError::runtime(EXIT_ERROR, format!("headless trigger failed: {err}"))
        })?;

    let ControlResponse::SessionToolResult(tool_reply) = reply else {
        runtime.shutdown_sync();
        return Err(CliError::runtime(
            EXIT_ERROR,
            "unexpected control response from headless CoreRuntime",
        ));
    };
    if !tool_reply.ok {
        runtime.shutdown_sync();
        emit_json_value(&tool_reply.body, format)?;
        return Ok(exit_code_for_status(tool_reply.status_code));
    }

    let rearm_os_if_applicable = |db_path: &PathBuf, task_id: &str| {
        if headless_only || should_skip_offline_os_sync(false) {
            return;
        }
        if let Ok(mut db) = WorkbenchDb::open(db_path) {
            let now = unix_epoch_ms();
            let cli_path = std::env::current_exe()
                .ok()
                .or_else(discover_workbench_cli_binary)
                .unwrap_or_else(|| PathBuf::from("p4d-cli"));
            let ctx = OsSchedulerContext::for_db(cli_path, db_path.clone(), now);
            let _ = rearm_triggered_task_with_driver(
                &mut db,
                &SystemOsSchedulerDriver,
                &ctx,
                task_id,
                now,
            );
        }
    };

    rearm_os_if_applicable(&db_path, &task_id);

    // If all fallback candidates already settled synchronously inside trigger_scheduled_task,
    // capture the terminal run directly so we don't spin waiting for a duplicate event.
    let initial_run: Option<workbench_core::schedule::ScheduledTaskRunRecord> = tool_reply
        .body
        .get("run")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let launched_run_id = initial_run
        .as_ref()
        .map(|r| r.run_id.clone())
        .unwrap_or_default();
    let mut final_run: Option<workbench_core::schedule::ScheduledTaskRunRecord> =
        initial_run.filter(|r| r.status.is_terminal());

    if final_run.is_none() {
        let deadline = Instant::now() + Duration::from_secs(wait_timeout_secs.clamp(5, 7_200));
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.min(Duration::from_millis(250));
            if let Some(seq_ev) = runtime.receiver().recv_timeout(wait) {
                if let CoreEvent::ScheduledTaskRunsUpdated {
                    task_id: ev_tid,
                    runs,
                } = seq_ev.event
                    && ev_tid == task_id
                    && let Some(matched) = runs
                        .into_iter()
                        .find(|r| r.run_id == launched_run_id && r.status.is_terminal())
                {
                    final_run = Some(matched);
                    break;
                }
            } else if !runtime.is_running() {
                break;
            }
        }
    }

    runtime.shutdown_sync();

    match final_run {
        Some(run) => {
            rearm_os_if_applicable(&db_path, &task_id);
            let ok = run.status == ScheduledRunStatus::Succeeded;
            emit_json_value(
                &json!({
                    "ok": ok,
                    "mode": "headless",
                    "run": run,
                }),
                format,
            )?;
            Ok(if ok { EXIT_OK } else { EXIT_ERROR })
        }
        None => {
            let timeout_msg = format!(
                "定时任务后台执行超时（已超过 {} 秒等待上限），已中止",
                wait_timeout_secs
            );
            if !launched_run_id.is_empty()
                && let Ok(mut db) = WorkbenchDb::open(&db_path)
            {
                let now = unix_epoch_ms();
                let tz = local_tz_offset_minutes_at(now);
                let next_run = db
                    .get_scheduled_task(&task_id)
                    .ok()
                    .flatten()
                    .and_then(|task| {
                        (task.enabled && !task.spec.is_one_shot())
                            .then(|| {
                                compute_next_run_at_ms(&task.spec, now, task.last_run_at_ms, tz)
                            })
                            .flatten()
                    });
                let _ = db.finish_scheduled_task_run(
                    &launched_run_id,
                    ScheduledRunStatus::Failed,
                    Some(&timeout_msg),
                    None,
                    next_run,
                    now,
                );
            }
            rearm_os_if_applicable(&db_path, &task_id);
            emit_json_value(
                &json!({
                    "ok": false,
                    "mode": "headless",
                    "error": "timeout",
                    "run_id": launched_run_id,
                    "message": format!("headless scheduled run exceeded {}s wait limit", wait_timeout_secs),
                }),
                format,
            )?;
            Ok(EXIT_ERROR)
        }
    }
}

fn run_schedule_action(
    action: ScheduleCliAction,
    pipe_override: Option<String>,
    token_override: Option<String>,
    format: OutputFormat,
    connect_timeout_ms: u64,
) -> Result<u8, CliError> {
    use workbench_core::control::discover_workbench_cli_binary;
    use workbench_core::schedule::{
        NoopOsSchedulerDriver, OsSchedulerContext, OsSchedulerDriver, ScheduleSpec,
        ScheduledTaskDraft, SystemOsSchedulerDriver, derive_scheduled_task_name_from_prompt,
        local_tz_offset_minutes_at, reconcile_os_scheduler_bidirectional,
        validate_schedule_spec_for_save,
    };
    use workbench_core::store::{StoreError, WorkbenchDb, default_workbench_db_path, unix_epoch_ms};

    match action {
        ScheduleCliAction::Create {
            prompt,
            workspace,
            name,
            task_id,
            spec,
            harness,
            model_id,
            thinking_level,
            permission_mode,
            fallback_models,
            fallback_triggers,
            enabled,
            db_path,
            no_os_sync,
        } => {
            if db_path.is_none() {
                let mut payload = Map::new();
                payload.insert("prompt".into(), Value::String(prompt.clone()));
                payload.insert("workspace".into(), Value::String(workspace.clone()));
                if let Some(ref n) = name {
                    payload.insert("name".into(), Value::String(n.clone()));
                }
                if let Some(ref id) = task_id {
                    payload.insert("task_id".into(), Value::String(id.clone()));
                }
                payload.insert(
                    "spec".into(),
                    serde_json::to_value(&spec).map_err(|err| {
                        CliError::runtime(EXIT_ERROR, format!("serialize schedule spec: {err}"))
                    })?,
                );
                payload.insert("harness".into(), Value::String(harness.code().to_string()));
                if let Some(ref m) = model_id {
                    payload.insert("model_id".into(), Value::String(m.clone()));
                }
                if let Some(t) = thinking_level {
                    payload.insert("thinking_level".into(), Value::String(t.code().to_string()));
                }
                if let Some(ref p) = permission_mode {
                    payload.insert("permission_mode".into(), Value::String(p.clone()));
                }
                if !fallback_models.is_empty() {
                    payload.insert(
                        "fallback_models".into(),
                        serde_json::to_value(&fallback_models).map_err(|err| {
                            CliError::runtime(EXIT_ERROR, format!("serialize fallback_models: {err}"))
                        })?,
                    );
                }
                if !fallback_triggers.is_empty() {
                    payload.insert(
                        "fallback_triggers".into(),
                        serde_json::to_value(&fallback_triggers).map_err(|err| {
                            CliError::runtime(
                                EXIT_ERROR,
                                format!("serialize fallback_triggers: {err}"),
                            )
                        })?,
                    );
                }
                payload.insert("enabled".into(), Value::Bool(enabled));

                if let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    "schedule_create",
                    Value::Object(payload),
                    format,
                    connect_timeout_ms,
                )? {
                    return Ok(code);
                }
            }

            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let mut db = WorkbenchDb::open(&db_path).map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
            })?;
            let now = unix_epoch_ms();
            let tz = local_tz_offset_minutes_at(now);
            let (project, _) = match db.resolve_or_open_schedule_workspace(&workspace, now) {
                Ok(pair) => pair,
                Err(StoreError::NotFound(msg)) => {
                    emit_json_value(
                        &json!({
                            "ok": false,
                            "mode": "offline",
                            "status_code": 404,
                            "error": "workspace_not_found",
                            "message": msg,
                        }),
                        format,
                    )?;
                    return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
                }
                Err(err) => {
                    return Err(CliError::runtime(EXIT_ERROR, err.to_string()));
                }
            };
            if (enabled || matches!(spec, ScheduleSpec::Cron { .. }))
                && let Err(msg) = validate_schedule_spec_for_save(&spec, now, tz)
            {
                emit_json_value(
                    &json!({
                        "ok": false,
                        "mode": "offline",
                        "status_code": 400,
                        "error": "invalid_schedule_spec",
                        "message": msg,
                    }),
                    format,
                )?;
                return Ok(EXIT_USAGE);
            }
            let effective_name = name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| derive_scheduled_task_name_from_prompt(&prompt));
            let draft = ScheduledTaskDraft {
                id: task_id,
                workspace_id: project.id,
                name: effective_name,
                prompt,
                harness,
                model_id,
                thinking_level,
                permission_mode,
                fallback_models,
                fallback_triggers,
                spec,
                enabled,
            };
            // R-223 round-2: Atomic `INSERT` (`create_scheduled_task`) eliminates TOCTOU races
            // when concurrent `schedule create` processes specify the same `--task-id`.
            let task = match db.create_scheduled_task(&draft, now) {
                Ok(t) => t,
                Err(StoreError::AlreadyExists(msg)) => {
                    emit_json_value(
                        &json!({
                            "ok": false,
                            "mode": "offline",
                            "status_code": 409,
                            "error": "already_exists",
                            "message": msg,
                        }),
                        format,
                    )?;
                    return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
                }
                Err(StoreError::InvalidInput(msg)) => {
                    emit_json_value(
                        &json!({
                            "ok": false,
                            "mode": "offline",
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": msg,
                        }),
                        format,
                    )?;
                    return Ok(EXIT_USAGE);
                }
                Err(err) => {
                    return Err(CliError::runtime(EXIT_ERROR, format!("create scheduled task: {err}")));
                }
            };
            sync_single_task_offline(&mut db, &db_path, &task.id, no_os_sync, now);
            let latest = db.get_scheduled_task(&task.id).ok().flatten().unwrap_or(task);
            emit_json_value(
                &json!({ "ok": true, "mode": "offline", "db_path": db_path, "task": latest }),
                format,
            )?;
            Ok(EXIT_OK)
        }
        ScheduleCliAction::Update {
            task_id,
            prompt,
            workspace,
            name,
            spec,
            harness,
            model_id,
            clear_model,
            thinking_level,
            clear_thinking,
            permission_mode,
            clear_permission,
            fallback_models,
            clear_fallbacks,
            fallback_triggers,
            enabled,
            db_path,
            no_os_sync,
        } => {
            if db_path.is_none() {
                let mut payload = Map::new();
                payload.insert("task_id".into(), Value::String(task_id.clone()));
                if let Some(ref p) = prompt {
                    payload.insert("prompt".into(), Value::String(p.clone()));
                }
                if let Some(ref w) = workspace {
                    payload.insert("workspace".into(), Value::String(w.clone()));
                }
                if let Some(ref n) = name {
                    payload.insert("name".into(), Value::String(n.clone()));
                }
                if let Some(ref s) = spec {
                    payload.insert(
                        "spec".into(),
                        serde_json::to_value(s).map_err(|err| {
                            CliError::runtime(EXIT_ERROR, format!("serialize schedule spec: {err}"))
                        })?,
                    );
                }
                if let Some(h) = harness {
                    payload.insert("harness".into(), Value::String(h.code().to_string()));
                }
                if clear_model {
                    payload.insert("clear_model".into(), Value::Bool(true));
                } else if let Some(ref m) = model_id {
                    payload.insert("model_id".into(), Value::String(m.clone()));
                }
                if clear_thinking {
                    payload.insert("clear_thinking".into(), Value::Bool(true));
                } else if let Some(t) = thinking_level {
                    payload.insert("thinking_level".into(), Value::String(t.code().to_string()));
                }
                if clear_permission {
                    payload.insert("clear_permission".into(), Value::Bool(true));
                } else if let Some(ref p) = permission_mode {
                    payload.insert("permission_mode".into(), Value::String(p.clone()));
                }
                if clear_fallbacks {
                    payload.insert("clear_fallbacks".into(), Value::Bool(true));
                } else if let Some(ref fb) = fallback_models {
                    payload.insert(
                        "fallback_models".into(),
                        serde_json::to_value(fb).map_err(|err| {
                            CliError::runtime(EXIT_ERROR, format!("serialize fallback_models: {err}"))
                        })?,
                    );
                }
                if let Some(ref tr) = fallback_triggers {
                    payload.insert(
                        "fallback_triggers".into(),
                        serde_json::to_value(tr).map_err(|err| {
                            CliError::runtime(
                                EXIT_ERROR,
                                format!("serialize fallback_triggers: {err}"),
                            )
                        })?,
                    );
                }
                if let Some(en) = enabled {
                    payload.insert("enabled".into(), Value::Bool(en));
                }

                if let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    "schedule_update",
                    Value::Object(payload),
                    format,
                    connect_timeout_ms,
                )? {
                    return Ok(code);
                }
            }

            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let mut db = WorkbenchDb::open(&db_path).map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
            })?;
            let now = unix_epoch_ms();
            let tz = local_tz_offset_minutes_at(now);
            let Some(existing) = db
                .get_scheduled_task(&task_id)
                .map_err(|err| CliError::runtime(EXIT_ERROR, format!("get scheduled task: {err}")))?
            else {
                emit_json_value(
                    &json!({
                        "ok": false,
                        "mode": "offline",
                        "status_code": 404,
                        "error": "not_found",
                        "message": format!("scheduled task '{task_id}' not found"),
                    }),
                    format,
                )?;
                return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
            };
            let resolved_ws_id = match workspace {
                Some(ref raw_ws) => match db.resolve_or_open_schedule_workspace(raw_ws, now) {
                    Ok((proj, _)) => proj.id,
                    Err(StoreError::NotFound(msg)) => {
                        emit_json_value(
                            &json!({
                                "ok": false,
                                "mode": "offline",
                                "status_code": 404,
                                "error": "workspace_not_found",
                                "message": msg,
                            }),
                            format,
                        )?;
                        return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
                    }
                    Err(err) => return Err(CliError::runtime(EXIT_ERROR, err.to_string())),
                },
                None => existing.workspace_id,
            };
            let next_spec = spec.unwrap_or(existing.spec);
            let next_enabled = enabled.unwrap_or(existing.enabled);
            if (next_enabled || matches!(next_spec, ScheduleSpec::Cron { .. }))
                && let Err(msg) = validate_schedule_spec_for_save(&next_spec, now, tz)
            {
                emit_json_value(
                    &json!({
                        "ok": false,
                        "mode": "offline",
                        "status_code": 400,
                        "error": "invalid_schedule_spec",
                        "message": msg,
                    }),
                    format,
                )?;
                return Ok(EXIT_USAGE);
            }
            let draft = ScheduledTaskDraft {
                id: Some(task_id.clone()),
                workspace_id: resolved_ws_id,
                name: name.unwrap_or(existing.name),
                prompt: prompt.unwrap_or(existing.prompt),
                harness: harness.unwrap_or(existing.harness),
                model_id: if clear_model {
                    None
                } else {
                    model_id.or(existing.model_id)
                },
                thinking_level: if clear_thinking {
                    None
                } else {
                    thinking_level.or(existing.thinking_level)
                },
                permission_mode: if clear_permission {
                    None
                } else {
                    permission_mode.or(existing.permission_mode)
                },
                fallback_models: if clear_fallbacks {
                    Vec::new()
                } else {
                    fallback_models.unwrap_or(existing.fallback_models)
                },
                fallback_triggers: fallback_triggers.unwrap_or(existing.fallback_triggers),
                spec: next_spec,
                enabled: next_enabled,
            };
            let task = match db.upsert_scheduled_task(&draft, now) {
                Ok(t) => t,
                Err(StoreError::InvalidInput(msg)) => {
                    emit_json_value(
                        &json!({
                            "ok": false,
                            "mode": "offline",
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": msg,
                        }),
                        format,
                    )?;
                    return Ok(EXIT_USAGE);
                }
                Err(err) => {
                    return Err(CliError::runtime(EXIT_ERROR, format!("update scheduled task: {err}")));
                }
            };
            sync_single_task_offline(&mut db, &db_path, &task.id, no_os_sync, now);
            let latest = db.get_scheduled_task(&task.id).ok().flatten().unwrap_or(task);
            emit_json_value(
                &json!({ "ok": true, "mode": "offline", "db_path": db_path, "task": latest }),
                format,
            )?;
            Ok(EXIT_OK)
        }
        ScheduleCliAction::Enable {
            task_id,
            db_path,
            no_os_sync,
        } => set_schedule_enabled_action(
            task_id,
            true,
            db_path,
            no_os_sync,
            pipe_override.as_deref(),
            token_override.as_deref(),
            format,
            connect_timeout_ms,
        ),
        ScheduleCliAction::Disable {
            task_id,
            db_path,
            no_os_sync,
        } => set_schedule_enabled_action(
            task_id,
            false,
            db_path,
            no_os_sync,
            pipe_override.as_deref(),
            token_override.as_deref(),
            format,
            connect_timeout_ms,
        ),
        ScheduleCliAction::Delete {
            task_id,
            db_path,
            no_os_sync,
        } => {
            if db_path.is_none()
                && let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    "schedule_delete",
                    json!({ "task_id": task_id }),
                    format,
                    connect_timeout_ms,
                )?
            {
                return Ok(code);
            }

            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let mut db = WorkbenchDb::open(&db_path).map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
            })?;
            let now = unix_epoch_ms();
            let Some(deleted) = db
                .delete_scheduled_task(&task_id)
                .map_err(|err| CliError::runtime(EXIT_ERROR, format!("delete scheduled task: {err}")))?
            else {
                emit_json_value(
                    &json!({
                        "ok": false,
                        "mode": "offline",
                        "status_code": 404,
                        "error": "not_found",
                        "message": format!("scheduled task '{task_id}' not found"),
                    }),
                    format,
                )?;
                return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
            };
            if !should_skip_offline_os_sync(no_os_sync) {
                let cli_path = std::env::current_exe()
                    .ok()
                    .or_else(discover_workbench_cli_binary)
                    .unwrap_or_else(|| PathBuf::from("p4d-cli"));
                let ctx = OsSchedulerContext::for_db(cli_path, db_path.clone(), now);
                let _ = SystemOsSchedulerDriver.remove(
                    &deleted.id,
                    deleted.os_scheduler_task_id.as_deref(),
                    &ctx,
                );
            }
            emit_json_value(
                &json!({ "ok": true, "mode": "offline", "db_path": db_path, "deleted": deleted }),
                format,
            )?;
            Ok(EXIT_OK)
        }
        ScheduleCliAction::Run {
            task_id,
            db_path,
            run_id,
            headless_only,
            wait_timeout_secs,
        } => {
            if !headless_only
                && db_path.is_none()
                && let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    "schedule_run",
                    json!({ "task_id": task_id, "run_id": run_id }),
                    format,
                    connect_timeout_ms,
                )?
            {
                return Ok(code);
            }
            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            run_headless_schedule_trigger(
                task_id,
                db_path,
                run_id,
                "cli_manual",
                true,
                headless_only,
                wait_timeout_secs,
                format,
            )
        }
        ScheduleCliAction::List { db_path } => {
            if db_path.is_none() {
                // Inside an interactive agent session (`P4D_SESSION_TOKEN` / `--token` distinct
                // from the system scheduler endpoint token), `p4d-cli schedule list` lists
                // in-session wake timers (`WO-192`); otherwise it preserves system scheduled tasks.
                let explicit_or_env_token = token_override
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        non_empty_env_with_fallbacks(
                            ENV_SESSION_TOKEN,
                            LEGACY_SB_ENV_SESSION_TOKEN,
                            LEGACY_ENV_SESSION_TOKEN,
                        )
                    });
                let is_agent_session_token = if let Some(ref tok) = explicit_or_env_token {
                    let ep_path = workbench_core::schedule::schedule_endpoint_path_for_db(
                        &default_workbench_db_path(),
                    );
                    let live_ep =
                        workbench_core::schedule::read_live_schedule_endpoint_file(&ep_path);
                    live_ep.as_ref().is_none_or(|ep| ep.token != *tok)
                } else {
                    false
                };
                let cmd_name = if is_agent_session_token {
                    "schedule_wake_list"
                } else {
                    "schedule_list"
                };
                if let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    cmd_name,
                    json!({}),
                    format,
                    connect_timeout_ms,
                )? {
                    return Ok(code);
                }
            }
            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let db = WorkbenchDb::open(&db_path).map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
            })?;
            let tasks = db
                .list_scheduled_tasks()
                .map_err(|err| CliError::runtime(EXIT_ERROR, format!("list scheduled tasks: {err}")))?;
            emit_json_value(
                &json!({ "ok": true, "mode": "offline", "db_path": db_path, "tasks": tasks }),
                format,
            )?;
            Ok(EXIT_OK)
        }
        ScheduleCliAction::Status { task_id, db_path } => {
            if db_path.is_none()
                && let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    "schedule_status",
                    json!({ "task_id": task_id }),
                    format,
                    connect_timeout_ms,
                )?
            {
                return Ok(code);
            }
            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let db = WorkbenchDb::open(&db_path).map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
            })?;
            let Some(task) = db
                .get_scheduled_task(&task_id)
                .map_err(|err| CliError::runtime(EXIT_ERROR, format!("get scheduled task: {err}")))?
            else {
                emit_json_value(
                    &json!({
                        "ok": false,
                        "mode": "offline",
                        "status_code": 404,
                        "error": "not_found",
                        "message": format!("scheduled task '{task_id}' not found"),
                    }),
                    format,
                )?;
                return Ok(EXIT_NOT_FOUND_OR_CONFLICT);
            };
            let runs = db
                .list_scheduled_task_runs(&task_id, 20)
                .unwrap_or_default();
            emit_json_value(
                &json!({ "ok": true, "mode": "offline", "task": task, "runs": runs }),
                format,
            )?;
            Ok(EXIT_OK)
        }
        ScheduleCliAction::Sync { db_path, dry_run } => {
            if !dry_run
                && db_path.is_none()
                && let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    None,
                    "schedule_sync",
                    json!({}),
                    format,
                    connect_timeout_ms,
                )?
            {
                return Ok(code);
            }
            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let mut db = WorkbenchDb::open(&db_path).map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("open db '{}': {err}", db_path.display()))
            })?;
            let now = unix_epoch_ms();
            let cli_path = std::env::current_exe()
                .ok()
                .or_else(discover_workbench_cli_binary)
                .unwrap_or_else(|| PathBuf::from("p4d-cli"));
            let ctx = OsSchedulerContext::for_db(cli_path, db_path.clone(), now);
            let driver: Box<dyn OsSchedulerDriver> = if dry_run || should_skip_offline_os_sync(false)
            {
                Box::new(NoopOsSchedulerDriver)
            } else {
                Box::new(SystemOsSchedulerDriver)
            };
            let report = reconcile_os_scheduler_bidirectional(&mut db, driver.as_ref(), &ctx, now);
            let ok = report.errors.is_empty();
            emit_json_value(
                &json!({ "ok": ok, "mode": "offline", "dry_run": dry_run, "report": report }),
                format,
            )?;
            Ok(if ok { EXIT_OK } else { EXIT_ERROR })
        }
        ScheduleCliAction::Trigger {
            task_id,
            db_path,
            run_id,
            force,
            headless_only,
            wait_timeout_secs,
        } => {
            let db_path = db_path.unwrap_or_else(default_workbench_db_path);
            let trigger_args = json!({
                "task_id": task_id,
                "run_id": run_id,
                "trigger_source": "os_scheduler",
                "force": force,
            });

            // Tier 1: If the desktop `p4d` instance is running, dispatch live over its control pipe.
            // Unified pre-check via `resolve_online_schedule_endpoint` rejects mismatched desktop
            // versions immediately without falling back to Tier 2 headless execution (`WO-160`).
            if !headless_only
                && let Some(code) = try_send_online_schedule_command(
                    pipe_override.as_deref(),
                    token_override.as_deref(),
                    Some(&db_path),
                    "schedule_trigger",
                    trigger_args,
                    format,
                    connect_timeout_ms.min(2_000),
                )?
            {
                return Ok(code);
            }

            // Tier 2: Desktop app is closed or unreachable — run standalone headless CoreRuntime
            // directly against SQLite (with full model fallback chain support).
            run_headless_schedule_trigger(
                task_id,
                db_path,
                run_id,
                "os_scheduler",
                force,
                headless_only,
                wait_timeout_secs,
                format,
            )
        }
    }
}

fn emit_response(resp: &PipeResponseFrame, format: OutputFormat) -> Result<(), CliError> {
    let payload = if resp.ok {
        resp.data.clone().unwrap_or_else(|| json!({ "ok": true }))
    } else {
        json!({
            "ok": false,
            "status_code": resp.status_code,
            "error": resp.error,
            "message": resp.message,
            "data": resp.data,
        })
    };
    let rendered = match format {
        OutputFormat::Json => serde_json::to_string_pretty(&payload),
        OutputFormat::Compact => serde_json::to_string(&payload),
    }
    .map_err(|err| CliError::runtime(EXIT_ERROR, format!("format JSON output: {err}")))?;
    println!("{rendered}");
    Ok(())
}

fn resolve_env_value(
    primary: Option<&str>,
    legacy_sb: Option<&str>,
    legacy_wb: Option<&str>,
) -> Option<String> {
    let clean = |v: Option<&str>| {
        v.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    clean(primary)
        .or_else(|| clean(legacy_sb))
        .or_else(|| clean(legacy_wb))
}

fn non_empty_env_with_fallbacks(primary: &str, legacy_sb: &str, legacy_wb: &str) -> Option<String> {
    let primary_val = std::env::var(primary).ok();
    let sb_val = std::env::var(legacy_sb).ok();
    let wb_val = std::env::var(legacy_wb).ok();
    resolve_env_value(
        primary_val.as_deref(),
        sb_val.as_deref(),
        wb_val.as_deref(),
    )
}

fn env_parent_pid() -> Option<u32> {
    non_empty_env_with_fallbacks(
        ENV_PARENT_PID,
        LEGACY_SB_ENV_PARENT_PID,
        LEGACY_ENV_PARENT_PID,
    )
    .and_then(|s| s.parse::<u32>().ok())
}

fn generate_default_request_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let seq = AUTO_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("cli-{}-{ms:x}-{seq}", std::process::id())
}

fn parse_args(raw_args: &[String]) -> Result<ParsedInvocation, CliError> {
    parse_args_with_stdin(raw_args, None)
}

fn read_bounded_proposal_stdin(max_bytes: usize) -> Result<String, CliError> {
    use std::io::Read as _;

    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    let mut handle = std::io::stdin().take((max_bytes as u64).saturating_add(1));
    handle
        .read_to_end(&mut buf)
        .map_err(|err| CliError::runtime(EXIT_ERROR, format!("read stdin for --json -: {err}")))?;
    if buf.len() > max_bytes {
        return Err(CliError::usage(format!(
            "proposal_too_large: stdin JSON payload exceeds {max_bytes} bytes limit"
        )));
    }
    String::from_utf8(buf)
        .map_err(|err| CliError::usage(format!("stdin --json - must be valid UTF-8: {err}")))
}

fn parse_args_with_stdin(
    raw_args: &[String],
    stdin_override: Option<&str>,
) -> Result<ParsedInvocation, CliError> {
    let mut pipe: Option<String> = None;
    let mut token: Option<String> = None;
    let mut format = OutputFormat::Json;
    let mut watch_parent_pid: Option<u32> = None;
    let mut timeout_ms = DEFAULT_CONNECT_TIMEOUT_MS;
    let mut positional: Vec<String> = Vec::new();
    let mut flags: Vec<(String, Option<String>)> = Vec::new();
    let mut warnings: Vec<&'static str> = Vec::new();

    if raw_args.is_empty() {
        return Ok(ParsedInvocation {
            pipe,
            token,
            format,
            watch_parent_pid,
            timeout_ms,
            warnings,
            action: CliAction::Help,
        });
    }

    let mut help_requested = false;
    let mut i = 0usize;
    while i < raw_args.len() {
        let arg = raw_args[i].as_str();
        match arg {
            "-h" | "--help" => {
                help_requested = true;
                break;
            }
            "-V" | "--version" => {
                return Ok(ParsedInvocation {
                    pipe,
                    token,
                    format,
                    watch_parent_pid,
                    timeout_ms,
                    warnings,
                    action: CliAction::Version,
                });
            }
            "--pipe" => {
                let val = next_flag_value(raw_args, &mut i, "--pipe")?;
                pipe = Some(val);
            }
            "--token" => {
                let val = next_flag_value(raw_args, &mut i, "--token")?;
                token = Some(val);
            }
            "--format" => {
                let val = next_flag_value(raw_args, &mut i, "--format")?;
                format = match val.trim().to_ascii_lowercase().as_str() {
                    "json" => OutputFormat::Json,
                    "compact" => OutputFormat::Compact,
                    other => {
                        return Err(CliError::usage(format!(
                            "unsupported --format '{other}' (expected 'json' or 'compact')"
                        )));
                    }
                };
            }
            "--watch-parent-pid" => {
                let val = next_flag_value(raw_args, &mut i, "--watch-parent-pid")?;
                let pid = val.trim().parse::<u32>().map_err(|err| {
                    CliError::usage(format!("invalid --watch-parent-pid '{val}': {err}"))
                })?;
                watch_parent_pid = Some(pid);
            }
            "--timeout-ms" => {
                let val = next_flag_value(raw_args, &mut i, "--timeout-ms")?;
                let ms = val.trim().parse::<u64>().map_err(|err| {
                    CliError::usage(format!("invalid --timeout-ms '{val}': {err}"))
                })?;
                timeout_ms = ms.clamp(100, 120_000);
            }
            "--watch"
            | "--include-terminal"
            | "--force"
            | "--headless-only"
            | "--dry-run"
            | "--disabled"
            | "--enabled"
            | "--clear-fallbacks"
            | "--clear-model"
            | "--clear-thinking"
            | "--clear-permission"
            | "--no-os-sync" => {
                if let Some(next) = raw_args.get(i + 1)
                    && (next.eq_ignore_ascii_case("true") || next.eq_ignore_ascii_case("false"))
                {
                    i += 1;
                    flags.push((arg.to_string(), Some(next.clone())));
                } else {
                    flags.push((arg.to_string(), Some("true".to_string())));
                }
            }
            other if other.starts_with("--") => {
                if let Some((k, v)) = other.split_once('=') {
                    flags.push((k.to_string(), Some(v.to_string())));
                } else {
                    let val = next_flag_value(raw_args, &mut i, other)?;
                    flags.push((other.to_string(), Some(val)));
                }
            }
            _ => positional.push(arg.to_string()),
        }
        i += 1;
    }

    if help_requested {
        let action = if let Some(group) = positional.first().map(String::as_str) {
            let verb = positional.get(1).map(String::as_str);
            subcommand_help_text(group, verb)
                .map(CliAction::SubcommandHelp)
                .unwrap_or(CliAction::Help)
        } else {
            CliAction::Help
        };
        return Ok(ParsedInvocation {
            pipe,
            token,
            format,
            watch_parent_pid,
            timeout_ms,
            warnings,
            action,
        });
    }

    // Single-token subcommand shorthand: `p4d-cli brief --id <id>` maps to `("brief", "read")`.
    let (group, verb): (&str, &str) = if positional.len() == 1 && positional[0] == "brief" {
        ("brief", "read")
    } else if positional.len() < 2 {
        return Err(CliError::usage(
            "expected subcommand: delegate start | brief | review verdict | context propose | thread read | thread send | thread status | thread cancel | thread watch | thread watches | schedule wake | schedule cancel | schedule create | schedule update | schedule enable | schedule disable | schedule delete | schedule run | schedule trigger | schedule list | schedule status | schedule sync",
        ));
    } else {
        (positional[0].as_str(), positional[1].as_str())
    };
    let mut args_map = Map::new();
    let mut top_request_id: Option<String> = None;

    match (group, verb) {
        ("delegate", "start") => {
            let mut saw_deprecated_watch_timeout = false;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--prompt" => {
                        args_map.insert("prompt".into(), Value::String(val));
                    }
                    "--route" => {
                        let normalized = val.trim().to_ascii_lowercase();
                        if normalized != "execute" && normalized != "review" {
                            return Err(CliError::usage(format!(
                                "unsupported --route '{}' (expected 'execute' or 'review')",
                                val.trim()
                            )));
                        }
                        args_map.insert("route".into(), Value::String(normalized));
                    }
                    "--brief" | "--brief-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty brief ID"
                            )));
                        }
                        args_map.insert("brief_id".into(), Value::String(trimmed.to_string()));
                    }
                    "--execution-delegation-id" | "--exec-delegation-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty delegation ID"
                            )));
                        }
                        args_map.insert(
                            "execution_delegation_id".into(),
                            Value::String(trimmed.to_string()),
                        );
                    }
                    "--request-id" => {
                        top_request_id = Some(val.clone());
                        args_map.insert("request_id".into(), Value::String(val));
                    }
                    "--harness" => {
                        args_map.insert("harness".into(), Value::String(val));
                    }
                    "--model" | "--model-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty model ID"
                            )));
                        }
                        args_map.insert("model_id".into(), Value::String(trimmed.to_string()));
                    }
                    "--thinking" | "--thinking-level" => {
                        let normalized = normalize_thinking_level_flag(&val, &k)?;
                        args_map.insert(
                            "thinking_level".into(),
                            Value::String(normalized.to_string()),
                        );
                    }
                    "--workspace-id" | "--workspace" | "--shared-workspace-id" => {
                        args_map.insert("workspace_id".into(), Value::String(val));
                    }
                    "--target-host-id" | "--host" | "--host-id" => {
                        args_map.insert("target_host_id".into(), Value::String(val));
                    }
                    "--watch" => {
                        let flag = parse_bool_flag(&val, "--watch")?;
                        args_map.insert("watch".into(), Value::Bool(flag));
                    }
                    "--watch-timeout-ms" | "--ttl-ms" => {
                        let _ = val.trim().parse::<i64>().map_err(|err| {
                            CliError::usage(format!("invalid {k} '{val}': {err}"))
                        })?;
                        saw_deprecated_watch_timeout = true;
                    }
                    "--worktree" | "--worktree-branch" => {
                        let valid = validate_cli_git_ref_flag(&val, &k)?;
                        args_map.insert("worktree".into(), Value::String(valid));
                    }
                    "--base" | "--base-ref" | "--worktree-base" | "--worktree-base-ref" => {
                        let valid = validate_cli_git_ref_flag(&val, &k)?;
                        args_map.insert("worktree_base_ref".into(), Value::String(valid));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'delegate start'"
                        )));
                    }
                }
            }
            if saw_deprecated_watch_timeout {
                warnings.push(WATCH_TIMEOUT_DEPRECATION_WARNING);
                // Legacy compat: passing only --watch-timeout-ms implicitly enables a
                // lifecycle-bound watch, while an explicit `--watch false` takes precedence.
                args_map
                    .entry("watch".to_string())
                    .or_insert(Value::Bool(true));
            }
            if args_map.contains_key("worktree_base_ref") && !args_map.contains_key("worktree") {
                return Err(CliError::usage(
                    "'--base' / '--base-ref' requires '--worktree <branch>'",
                ));
            }
            if !args_map.contains_key("prompt") && !args_map.contains_key("brief_id") {
                return Err(CliError::usage(
                    "'delegate start' requires --prompt <text> or --brief <id>",
                ));
            }
            if !args_map.contains_key("request_id") {
                let generated = generate_default_request_id();
                top_request_id = Some(generated.clone());
                args_map.insert("request_id".into(), Value::String(generated));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "delegate_start",
                    request_id: top_request_id,
                    args: args_map,
                },
            })
        }
        ("brief", "read") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--id" | "--brief-id" | "--brief" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty brief ID"
                            )));
                        }
                        args_map.insert("brief_id".into(), Value::String(trimmed.to_string()));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'brief'"
                        )));
                    }
                }
            }
            if !args_map.contains_key("brief_id") {
                return Err(CliError::usage("'brief' requires --id <brief_id>"));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "brief_read",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("review", "verdict") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--verification-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty verification ID"
                            )));
                        }
                        args_map.insert(
                            "verification_id".into(),
                            Value::String(trimmed.to_string()),
                        );
                    }
                    "--status" => {
                        let normalized = val.trim().to_ascii_lowercase();
                        if normalized != "passed" && normalized != "failed" {
                            return Err(CliError::usage(format!(
                                "unsupported --status '{}' (expected 'passed' or 'failed')",
                                val.trim()
                            )));
                        }
                        args_map.insert("status".into(), Value::String(normalized));
                    }
                    "--summary" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(
                                "flag '--summary' requires a non-empty summary",
                            ));
                        }
                        args_map.insert("summary".into(), Value::String(trimmed.to_string()));
                    }
                    "--evidence-json" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(
                                "flag '--evidence-json' requires valid JSON",
                            ));
                        }
                        serde_json::from_str::<Value>(trimmed).map_err(|err| {
                            CliError::usage(format!("invalid --evidence-json: {err}"))
                        })?;
                        args_map.insert(
                            "evidence_json".into(),
                            Value::String(trimmed.to_string()),
                        );
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'review verdict'"
                        )));
                    }
                }
            }
            if !args_map.contains_key("verification_id") {
                return Err(CliError::usage(
                    "'review verdict' requires --verification-id <id>",
                ));
            }
            if !args_map.contains_key("status") {
                return Err(CliError::usage(
                    "'review verdict' requires --status passed|failed",
                ));
            }
            if !args_map.contains_key("summary") {
                return Err(CliError::usage(
                    "'review verdict' requires --summary <text>",
                ));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "review_submit_verdict",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("context", "propose") => {
            let mut json_spec: Option<String> = None;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--json" => {
                        if json_spec.is_some() {
                            return Err(CliError::usage(
                                "flag '--json' must not be specified more than once",
                            ));
                        }
                        json_spec = Some(val);
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown or forbidden flag '{other}' for 'context propose' (only '--json -' is accepted; --db-path/--thread-id/--project-id/--host/--auto-approve are prohibited)"
                        )));
                    }
                }
            }
            let raw_spec = json_spec.ok_or_else(|| {
                CliError::usage("'context propose' requires --json - (reading UTF-8 JSON from stdin)")
            })?;
            let max_bytes = workbench_core::context::MAX_PROPOSAL_REQUEST_BYTES;
            let raw_json = if raw_spec.trim() == "-" {
                match stdin_override {
                    Some(text) => {
                        if text.len() > max_bytes {
                            return Err(CliError::usage(format!(
                                "proposal_too_large: stdin JSON payload exceeds {max_bytes} bytes limit"
                            )));
                        }
                        text.to_string()
                    }
                    None => read_bounded_proposal_stdin(max_bytes)?,
                }
            } else {
                if raw_spec.len() > max_bytes {
                    return Err(CliError::usage(format!(
                        "proposal_too_large: JSON payload exceeds {max_bytes} bytes limit"
                    )));
                }
                raw_spec
            };
            let trimmed_json = raw_json.trim();
            if trimmed_json.is_empty() {
                return Err(CliError::usage(
                    "'context propose --json' payload must not be empty",
                ));
            }
            let parsed_val: Value = serde_json::from_str(trimmed_json).map_err(|err| {
                CliError::usage(format!("invalid JSON for 'context propose': {err}"))
            })?;
            let mut obj = match parsed_val {
                Value::Object(map) => map,
                _ => {
                    return Err(CliError::usage(
                        "'context propose' JSON payload must be a JSON object",
                    ));
                }
            };
            for forbidden_field in [
                "db_path",
                "thread_id",
                "caller_thread_id",
                "project_id",
                "workspace_id",
                "host_id",
                "target_host_id",
                "auto_approve",
                "force",
            ] {
                if obj.contains_key(forbidden_field) {
                    return Err(CliError::usage(format!(
                        "forbidden field '{forbidden_field}' in 'context propose' payload"
                    )));
                }
            }
            let kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            if kind != "fact" && kind != "credential_guide" {
                return Err(CliError::usage(
                    "'context propose' JSON requires \"kind\": \"fact\" | \"credential_guide\"",
                ));
            }
            let req_id = obj
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(generate_default_request_id);
            top_request_id = Some(req_id.clone());
            obj.insert("request_id".into(), Value::String(req_id));

            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "context_propose",
                    request_id: top_request_id,
                    args: obj,
                },
            })
        }
        ("context", forbidden @ ("approve" | "edit" | "revoke" | "resolve" | "force")) => {
            Err(CliError::usage(format!(
                "subcommand 'context {forbidden}' is forbidden for model sessions; only 'context propose --json -' is allowed"
            )))
        }
        ("thread", "read") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--thread-id" | "--uri" => {
                        args_map.insert("thread_id".into(), Value::String(val));
                    }
                    "--host" | "--host-id" | "--target-host-id" => {
                        args_map.insert("host_id".into(), Value::String(val));
                    }
                    "--workspace" | "--workspace-id" | "--shared-workspace-id" => {
                        args_map.insert("shared_workspace_id".into(), Value::String(val));
                    }
                    "--view" => {
                        args_map.insert("view".into(), Value::String(val));
                    }
                    "--at-seq" | "--cursor-seq" => {
                        let n = val.trim().parse::<i64>().map_err(|err| {
                            CliError::usage(format!("invalid {k} '{val}': {err}"))
                        })?;
                        if let Some(existing) = args_map.get("at_seq").and_then(Value::as_i64)
                            && existing != n
                        {
                            return Err(CliError::usage(format!(
                                "conflicting --at-seq ({existing}) and --cursor-seq ({n})"
                            )));
                        }
                        args_map.insert("at_seq".into(), Value::Number(n.into()));
                    }
                    "--expected-sha256" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(
                                "flag '--expected-sha256' requires a non-empty SHA-256 hex digest",
                            ));
                        }
                        args_map.insert(
                            "expected_sha256".into(),
                            Value::String(trimmed.to_string()),
                        );
                    }
                    "--before-seq" => {
                        let n = val.trim().parse::<i64>().map_err(|err| {
                            CliError::usage(format!("invalid --before-seq '{val}': {err}"))
                        })?;
                        args_map.insert("before_seq".into(), Value::Number(n.into()));
                    }
                    "--after-seq" => {
                        let n = val.trim().parse::<i64>().map_err(|err| {
                            CliError::usage(format!("invalid --after-seq '{val}': {err}"))
                        })?;
                        args_map.insert("after_seq".into(), Value::Number(n.into()));
                    }
                    "--limit" => {
                        let n = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --limit '{val}': {err}"))
                        })?;
                        args_map.insert("limit".into(), Value::Number(n.into()));
                    }
                    "--max-bytes" => {
                        let n = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --max-bytes '{val}': {err}"))
                        })?;
                        args_map.insert("max_bytes".into(), Value::Number(n.into()));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'thread read'"
                        )));
                    }
                }
            }
            if !args_map.contains_key("thread_id") {
                return Err(CliError::usage(
                    "'thread read' requires --thread-id <id|thread://uri>",
                ));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "thread_read",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("thread", "send") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--thread-id" | "--uri" => {
                        args_map.insert("thread_id".into(), Value::String(val));
                    }
                    "--host" | "--host-id" | "--target-host-id" => {
                        args_map.insert("host_id".into(), Value::String(val));
                    }
                    "--workspace" | "--workspace-id" | "--shared-workspace-id" => {
                        args_map.insert("shared_workspace_id".into(), Value::String(val));
                    }
                    "--message" | "--prompt" => {
                        args_map.insert("message".into(), Value::String(val));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'thread send'"
                        )));
                    }
                }
            }
            if !args_map.contains_key("thread_id") || !args_map.contains_key("message") {
                return Err(CliError::usage(
                    "'thread send' requires --thread-id <id> and --message <text>",
                ));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "thread_send",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("thread", "status") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--delegation-id" => {
                        args_map.insert("delegation_id".into(), Value::String(val));
                    }
                    "--request-id" => {
                        top_request_id = Some(val.clone());
                        args_map.insert("request_id".into(), Value::String(val));
                    }
                    "--thread-id" => {
                        args_map.insert("thread_id".into(), Value::String(val));
                    }
                    "--limit" => {
                        let n = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --limit '{val}': {err}"))
                        })?;
                        args_map.insert("limit".into(), Value::Number(n.into()));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'thread status'"
                        )));
                    }
                }
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "thread_status",
                    request_id: top_request_id,
                    args: args_map,
                },
            })
        }
        ("thread", "cancel") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--delegation-id" => {
                        args_map.insert("delegation_id".into(), Value::String(val));
                    }
                    "--request-id" => {
                        top_request_id = Some(val.clone());
                        args_map.insert("request_id".into(), Value::String(val));
                    }
                    "--thread-id" | "--uri" => {
                        args_map.insert("thread_id".into(), Value::String(val));
                    }
                    "--host" | "--host-id" | "--target-host-id" => {
                        args_map.insert("host_id".into(), Value::String(val));
                    }
                    "--workspace" | "--workspace-id" | "--shared-workspace-id" => {
                        args_map.insert("shared_workspace_id".into(), Value::String(val));
                    }
                    "--reason" => {
                        args_map.insert("reason".into(), Value::String(val));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'thread cancel'"
                        )));
                    }
                }
            }
            if !args_map.contains_key("delegation_id")
                && !args_map.contains_key("request_id")
                && !args_map.contains_key("thread_id")
            {
                return Err(CliError::usage(
                    "'thread cancel' requires --delegation-id <id>, --request-id <id>, or --thread-id <id>",
                ));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "thread_cancel",
                    request_id: top_request_id,
                    args: args_map,
                },
            })
        }
        ("thread", "watch") => {
            let mut saw_deprecated_watch_timeout = false;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--thread-id" | "--target-thread-id" | "--uri" => {
                        args_map.insert("target_thread_id".into(), Value::String(val));
                    }
                    "--host" | "--host-id" | "--target-host-id" => {
                        args_map.insert("host_id".into(), Value::String(val));
                    }
                    "--workspace" | "--workspace-id" | "--shared-workspace-id" => {
                        args_map.insert("shared_workspace_id".into(), Value::String(val));
                    }
                    "--notify-thread-id" | "--notify" => {
                        args_map.insert("notify_thread_id".into(), Value::String(val));
                    }
                    "--watch-timeout-ms" | "--ttl-ms" => {
                        let _ = val.trim().parse::<i64>().map_err(|err| {
                            CliError::usage(format!("invalid {k} '{val}': {err}"))
                        })?;
                        saw_deprecated_watch_timeout = true;
                    }
                    "--delegation-id" | "--delegation-request-id" => {
                        args_map.insert("delegation_request_id".into(), Value::String(val));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'thread watch'"
                        )));
                    }
                }
            }
            if saw_deprecated_watch_timeout {
                warnings.push(WATCH_TIMEOUT_DEPRECATION_WARNING);
            }
            if !args_map.contains_key("target_thread_id") {
                return Err(CliError::usage(
                    "'thread watch' requires --thread-id <id|thread://uri>",
                ));
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "thread_watch",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("thread", "watches") => {
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--thread-id" | "--target-thread-id" => {
                        args_map.insert("target_thread_id".into(), Value::String(val));
                    }
                    "--notify-thread-id" | "--notify" => {
                        args_map.insert("notify_thread_id".into(), Value::String(val));
                    }
                    "--state" => {
                        args_map.insert("state".into(), Value::String(val));
                    }
                    "--include-terminal" => {
                        let flag = parse_bool_flag(&val, "--include-terminal")?;
                        args_map.insert("include_terminal".into(), Value::Bool(flag));
                    }
                    "--limit" => {
                        let n = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --limit '{val}': {err}"))
                        })?;
                        args_map.insert("limit".into(), Value::Number(n.into()));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'thread watches'"
                        )));
                    }
                }
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "thread_watches",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("schedule", "create") => {
            let mut prompt: Option<String> = None;
            let mut workspace: Option<String> = None;
            let mut name: Option<String> = None;
            let mut task_id: Option<String> = None;
            let mut daily: Option<String> = None;
            let mut workdays: Option<String> = None;
            let mut weekly: Option<String> = None;
            let mut at_time: Option<String> = None;
            let mut every: Option<String> = None;
            let mut once: Option<String> = None;
            let mut cron: Option<String> = None;
            let mut harness = workbench_core::model::HarnessKind::Codex;
            let mut model_id: Option<String> = None;
            let mut thinking_level: Option<workbench_core::model::ThinkingLevel> = None;
            let mut permission_mode: Option<String> = None;
            let mut fallback_models = Vec::new();
            let mut fallback_triggers = Vec::new();
            let mut disabled = false;
            let mut db_path: Option<PathBuf> = None;
            let mut no_os_sync = false;

            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--prompt" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--prompt' requires non-empty text"));
                        }
                        prompt = Some(trimmed.to_string());
                    }
                    "--workspace" | "--workspace-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a workspace ID or path"
                            )));
                        }
                        workspace = Some(trimmed.to_string());
                    }
                    "--name" => {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            name = Some(trimmed.to_string());
                        }
                    }
                    "--task-id" | "--id" => {
                        let trimmed = val.trim();
                        if !workbench_core::schedule::is_valid_schedule_task_id(trimmed) {
                            return Err(CliError::usage(format!(
                                "invalid --task-id '{trimmed}' (expected 1-64 ASCII alphanumeric, '_' or '-')"
                            )));
                        }
                        task_id = Some(trimmed.to_string());
                    }
                    "--daily" => daily = Some(val),
                    "--workdays" => workdays = Some(val),
                    "--weekly" => weekly = Some(val),
                    "--at" => at_time = Some(val),
                    "--every" => every = Some(val),
                    "--once" => once = Some(val),
                    "--cron" => cron = Some(val),
                    "--harness" => {
                        harness = workbench_core::model::HarnessKind::from_code(&val).ok_or_else(
                            || {
                                CliError::usage(format!(
                                    "unsupported --harness '{val}' (expected codex, pi, agy, opencode, qwen, kilo, omp, or cline)"
                                ))
                            },
                        )?;
                    }
                    "--model" | "--model-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty model ID"
                            )));
                        }
                        model_id = Some(trimmed.to_string());
                    }
                    "--thinking" | "--thinking-level" => {
                        let code = normalize_thinking_level_flag(&val, &k)?;
                        thinking_level = workbench_core::model::ThinkingLevel::from_code(code);
                    }
                    "--permission" | "--permission-mode" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty permission mode"
                            )));
                        }
                        permission_mode = Some(trimmed.to_string());
                    }
                    "--fallback" => {
                        let target = workbench_core::schedule::parse_fallback_target_cli_spec(&val)
                            .map_err(CliError::usage)?;
                        fallback_models.push(target);
                    }
                    "--fallback-on" => {
                        let parsed = workbench_core::schedule::parse_fallback_triggers_csv(&val)
                            .map_err(CliError::usage)?;
                        fallback_triggers = parsed;
                    }
                    "--disabled" => {
                        disabled = parse_bool_flag(&val, "--disabled")?;
                    }
                    "--enabled" => {
                        disabled = !parse_bool_flag(&val, "--enabled")?;
                    }
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--no-os-sync" => {
                        no_os_sync = parse_bool_flag(&val, "--no-os-sync")?;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule create'"
                        )));
                    }
                }
            }

            let prompt = prompt.ok_or_else(|| {
                CliError::usage("'schedule create' requires --prompt <text>")
            })?;
            let workspace = workspace.ok_or_else(|| {
                CliError::usage("'schedule create' requires --workspace <id_or_path>")
            })?;
            let spec = parse_cli_schedule_spec_flags(
                daily, workdays, weekly, at_time, every, once, cron, true,
            )?
            .ok_or_else(|| {
                CliError::usage(
                    "'schedule create' requires one schedule flag (--daily / --workdays / --weekly ... --at / --every / --once / --cron)",
                )
            })?;

            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::Create {
                    prompt,
                    workspace,
                    name,
                    task_id,
                    spec,
                    harness,
                    model_id,
                    thinking_level,
                    permission_mode,
                    fallback_models,
                    fallback_triggers,
                    enabled: !disabled,
                    db_path,
                    no_os_sync,
                }),
            })
        }
        ("schedule", "update") => {
            let mut task_id: Option<String> = None;
            let mut prompt: Option<String> = None;
            let mut workspace: Option<String> = None;
            let mut name: Option<String> = None;
            let mut daily: Option<String> = None;
            let mut workdays: Option<String> = None;
            let mut weekly: Option<String> = None;
            let mut at_time: Option<String> = None;
            let mut every: Option<String> = None;
            let mut once: Option<String> = None;
            let mut cron: Option<String> = None;
            let mut harness: Option<workbench_core::model::HarnessKind> = None;
            let mut model_id: Option<String> = None;
            let mut clear_model = false;
            let mut thinking_level: Option<workbench_core::model::ThinkingLevel> = None;
            let mut clear_thinking = false;
            let mut permission_mode: Option<String> = None;
            let mut clear_permission = false;
            let mut fallback_models: Option<Vec<workbench_core::schedule::ScheduledTaskFallbackTarget>> = None;
            let mut clear_fallbacks = false;
            let mut fallback_triggers: Option<Vec<workbench_core::schedule::ScheduledTaskFallbackTrigger>> = None;
            let mut enabled: Option<bool> = None;
            let mut saw_enabled_flag = false;
            let mut saw_disabled_flag = false;
            let mut db_path: Option<PathBuf> = None;
            let mut no_os_sync = false;

            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--task-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--task-id' requires a non-empty value"));
                        }
                        task_id = Some(trimmed.to_string());
                    }
                    "--prompt" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--prompt' requires non-empty text"));
                        }
                        prompt = Some(trimmed.to_string());
                    }
                    "--workspace" | "--workspace-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a workspace ID or path"
                            )));
                        }
                        workspace = Some(trimmed.to_string());
                    }
                    "--name" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--name' requires non-empty text"));
                        }
                        name = Some(trimmed.to_string());
                    }
                    "--daily" => daily = Some(val),
                    "--workdays" => workdays = Some(val),
                    "--weekly" => weekly = Some(val),
                    "--at" => at_time = Some(val),
                    "--every" => every = Some(val),
                    "--once" => once = Some(val),
                    "--cron" => cron = Some(val),
                    "--harness" => {
                        harness = Some(
                            workbench_core::model::HarnessKind::from_code(&val).ok_or_else(|| {
                                CliError::usage(format!(
                                    "unsupported --harness '{val}' (expected codex, pi, agy, opencode, qwen, kilo, omp, or cline)"
                                ))
                            })?,
                        );
                    }
                    "--model" | "--model-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty model ID"
                            )));
                        }
                        model_id = Some(trimmed.to_string());
                    }
                    "--clear-model" => {
                        clear_model = parse_bool_flag(&val, "--clear-model")?;
                    }
                    "--thinking" | "--thinking-level" => {
                        let code = normalize_thinking_level_flag(&val, &k)?;
                        thinking_level = workbench_core::model::ThinkingLevel::from_code(code);
                    }
                    "--clear-thinking" => {
                        clear_thinking = parse_bool_flag(&val, "--clear-thinking")?;
                    }
                    "--permission" | "--permission-mode" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty permission mode"
                            )));
                        }
                        permission_mode = Some(trimmed.to_string());
                    }
                    "--clear-permission" => {
                        clear_permission = parse_bool_flag(&val, "--clear-permission")?;
                    }
                    "--fallback" => {
                        let target = workbench_core::schedule::parse_fallback_target_cli_spec(&val)
                            .map_err(CliError::usage)?;
                        fallback_models.get_or_insert_with(Vec::new).push(target);
                    }
                    "--clear-fallbacks" => {
                        clear_fallbacks = parse_bool_flag(&val, "--clear-fallbacks")?;
                    }
                    "--fallback-on" => {
                        let parsed = workbench_core::schedule::parse_fallback_triggers_csv(&val)
                            .map_err(CliError::usage)?;
                        fallback_triggers = Some(parsed);
                    }
                    "--disabled" => {
                        saw_disabled_flag = true;
                        enabled = Some(!parse_bool_flag(&val, "--disabled")?);
                    }
                    "--enabled" => {
                        saw_enabled_flag = true;
                        enabled = Some(parse_bool_flag(&val, "--enabled")?);
                    }
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--no-os-sync" => {
                        no_os_sync = parse_bool_flag(&val, "--no-os-sync")?;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule update'"
                        )));
                    }
                }
            }
            let task_id = task_id.ok_or_else(|| {
                CliError::usage("'schedule update' requires --task-id <id>")
            })?;
            if clear_model && model_id.is_some() {
                return Err(CliError::usage(
                    "cannot combine '--clear-model' with '--model'",
                ));
            }
            if clear_thinking && thinking_level.is_some() {
                return Err(CliError::usage(
                    "cannot combine '--clear-thinking' with '--thinking'",
                ));
            }
            if clear_permission && permission_mode.is_some() {
                return Err(CliError::usage(
                    "cannot combine '--clear-permission' with '--permission'",
                ));
            }
            if clear_fallbacks && fallback_models.is_some() {
                return Err(CliError::usage(
                    "cannot combine '--clear-fallbacks' with '--fallback'",
                ));
            }
            if saw_enabled_flag && saw_disabled_flag {
                return Err(CliError::usage(
                    "cannot combine '--enabled' with '--disabled'",
                ));
            }
            let spec = parse_cli_schedule_spec_flags(
                daily, workdays, weekly, at_time, every, once, cron, false,
            )?;

            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::Update {
                    task_id,
                    prompt,
                    workspace,
                    name,
                    spec,
                    harness,
                    model_id,
                    clear_model,
                    thinking_level,
                    clear_thinking,
                    permission_mode,
                    clear_permission,
                    fallback_models,
                    clear_fallbacks,
                    fallback_triggers,
                    enabled,
                    db_path,
                    no_os_sync,
                }),
            })
        }
        ("schedule", "enable") | ("schedule", "disable") | ("schedule", "delete") => {
            let mut task_id: Option<String> = None;
            let mut db_path: Option<PathBuf> = None;
            let mut no_os_sync = false;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--task-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--task-id' requires a non-empty value"));
                        }
                        task_id = Some(trimmed.to_string());
                    }
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--no-os-sync" => {
                        no_os_sync = parse_bool_flag(&val, "--no-os-sync")?;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule {verb}'"
                        )));
                    }
                }
            }
            let task_id = task_id.ok_or_else(|| {
                CliError::usage(format!("'schedule {verb}' requires --task-id <id>"))
            })?;
            let sched_action = match verb {
                "enable" => ScheduleCliAction::Enable {
                    task_id,
                    db_path,
                    no_os_sync,
                },
                "disable" => ScheduleCliAction::Disable {
                    task_id,
                    db_path,
                    no_os_sync,
                },
                _ => ScheduleCliAction::Delete {
                    task_id,
                    db_path,
                    no_os_sync,
                },
            };
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(sched_action),
            })
        }
        ("schedule", "run") => {
            let mut task_id: Option<String> = None;
            let mut db_path: Option<PathBuf> = None;
            let mut run_id: Option<String> = None;
            let mut headless_only = false;
            let mut wait_timeout_secs: u64 = 1_800;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--task-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--task-id' requires a non-empty value"));
                        }
                        task_id = Some(trimmed.to_string());
                    }
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--run-id" => {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            run_id = Some(trimmed.to_string());
                        }
                    }
                    "--headless-only" => {
                        headless_only = parse_bool_flag(&val, "--headless-only")?;
                    }
                    "--wait-timeout-secs" => {
                        wait_timeout_secs = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --wait-timeout-secs '{val}': {err}"))
                        })?;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule run'"
                        )));
                    }
                }
            }
            let task_id = task_id.ok_or_else(|| {
                CliError::usage("'schedule run' requires --task-id <id>")
            })?;
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::Run {
                    task_id,
                    db_path,
                    run_id,
                    headless_only,
                    wait_timeout_secs,
                }),
            })
        }
        ("schedule", "trigger") => {
            let mut task_id: Option<String> = None;
            let mut db_path: Option<PathBuf> = None;
            let mut run_id: Option<String> = None;
            let mut force = false;
            let mut headless_only = false;
            let mut wait_timeout_secs: u64 = 1_800;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--task-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--task-id' requires a non-empty value"));
                        }
                        task_id = Some(trimmed.to_string());
                    }
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--run-id" => {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            run_id = Some(trimmed.to_string());
                        }
                    }
                    "--force" => {
                        force = parse_bool_flag(&val, "--force")?;
                    }
                    "--headless-only" => {
                        headless_only = parse_bool_flag(&val, "--headless-only")?;
                    }
                    "--wait-timeout-secs" => {
                        wait_timeout_secs = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --wait-timeout-secs '{val}': {err}"))
                        })?;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule trigger'"
                        )));
                    }
                }
            }
            let task_id = task_id.ok_or_else(|| {
                CliError::usage("'schedule trigger' requires --task-id <id>")
            })?;
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::Trigger {
                    task_id,
                    db_path,
                    run_id,
                    force,
                    headless_only,
                    wait_timeout_secs,
                }),
            })
        }
        ("schedule", "wake") => {
            let mut after_seconds: Option<i64> = None;
            let mut at_raw: Option<String> = None;
            let mut message: Option<String> = None;
            let mut thread_id: Option<String> = None;
            let mut request_id: Option<String> = None;

            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--after-seconds" | "--after" => {
                        let secs = val.trim().parse::<i64>().map_err(|err| {
                            CliError::usage(format!("invalid {k} '{val}': {err}"))
                        })?;
                        if secs <= 0 || secs > workbench_core::store::MAX_TIMER_DELAY_SECS {
                            return Err(CliError::usage(format!(
                                "invalid {k} '{val}': must be between 1 and {} seconds",
                                workbench_core::store::MAX_TIMER_DELAY_SECS
                            )));
                        }
                        after_seconds = Some(secs);
                    }
                    "--at" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(
                                "flag '--at' requires a non-empty RFC3339 or local timestamp",
                            ));
                        }
                        let now_ms = workbench_core::store::unix_epoch_ms();
                        let _ = workbench_core::store::parse_wake_at_local_to_epoch_ms(
                            trimmed, now_ms,
                        )
                        .map_err(CliError::usage)?;
                        at_raw = Some(trimmed.to_string());
                    }
                    "--message" | "--prompt" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires non-empty wake message text"
                            )));
                        }
                        message = Some(trimmed.to_string());
                    }
                    "--thread-id" | "--uri" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty thread ID"
                            )));
                        }
                        thread_id = Some(trimmed.to_string());
                    }
                    "--request-id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(
                                "flag '--request-id' requires a non-empty ID",
                            ));
                        }
                        request_id = Some(trimmed.to_string());
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule wake'"
                        )));
                    }
                }
            }

            if after_seconds.is_some() && at_raw.is_some() {
                return Err(CliError::usage(
                    "'schedule wake' accepts either --after-seconds <N> or --at <time>, not both",
                ));
            }
            if after_seconds.is_none() && at_raw.is_none() {
                return Err(CliError::usage(
                    "'schedule wake' requires --after-seconds <N> or --at <RFC3339_OR_LOCAL_TIME>",
                ));
            }
            let message = message.ok_or_else(|| {
                CliError::usage("'schedule wake' requires --message <text>")
            })?;

            args_map.insert("message".into(), Value::String(message));
            if let Some(secs) = after_seconds {
                args_map.insert("after_seconds".into(), Value::Number(secs.into()));
            }
            if let Some(at) = at_raw {
                args_map.insert("at".into(), Value::String(at));
            }
            if let Some(tid) = thread_id {
                args_map.insert("thread_id".into(), Value::String(tid));
            }
            if let Some(rid) = request_id {
                top_request_id = Some(rid.clone());
                args_map.insert("request_id".into(), Value::String(rid));
            }

            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "schedule_wake",
                    request_id: top_request_id,
                    args: args_map,
                },
            })
        }
        ("schedule", "cancel") => {
            let mut timer_id: Option<String> = None;
            let mut reason: Option<String> = None;

            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--timer-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty timer ID"
                            )));
                        }
                        timer_id = Some(trimmed.to_string());
                    }
                    "--reason" => {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            reason = Some(trimmed.to_string());
                        }
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule cancel'"
                        )));
                    }
                }
            }

            let timer_id = timer_id.ok_or_else(|| {
                CliError::usage("'schedule cancel' requires --timer-id <id>")
            })?;
            args_map.insert("timer_id".into(), Value::String(timer_id));
            if let Some(r) = reason {
                args_map.insert("reason".into(), Value::String(r));
            }

            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Command {
                    command_name: "schedule_cancel",
                    request_id: None,
                    args: args_map,
                },
            })
        }
        ("schedule", "list") => {
            let mut db_path: Option<PathBuf> = None;
            let mut thread_id: Option<String> = None;
            let mut include_terminal: Option<bool> = None;
            let mut limit: Option<u64> = None;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--thread-id" | "--uri" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage(format!(
                                "flag '{k}' requires a non-empty thread ID"
                            )));
                        }
                        thread_id = Some(trimmed.to_string());
                    }
                    "--include-terminal" => {
                        include_terminal = Some(parse_bool_flag(&val, "--include-terminal")?);
                    }
                    "--limit" => {
                        let n = val.trim().parse::<u64>().map_err(|err| {
                            CliError::usage(format!("invalid --limit '{val}': {err}"))
                        })?;
                        limit = Some(n);
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule list'"
                        )));
                    }
                }
            }
            if thread_id.is_some() || include_terminal.is_some() || limit.is_some() {
                if db_path.is_some() {
                    return Err(CliError::usage(
                        "'schedule list' cannot combine '--db-path' with in-session timer flags (--thread-id / --include-terminal / --limit)",
                    ));
                }
                if let Some(tid) = thread_id {
                    args_map.insert("thread_id".into(), Value::String(tid));
                }
                if let Some(inc) = include_terminal {
                    args_map.insert("include_terminal".into(), Value::Bool(inc));
                }
                if let Some(lim) = limit {
                    args_map.insert("limit".into(), Value::Number(lim.into()));
                }
                return Ok(ParsedInvocation {
                    pipe,
                    token,
                    format,
                    watch_parent_pid,
                    timeout_ms,
                    warnings,
                    action: CliAction::Command {
                        command_name: "schedule_wake_list",
                        request_id: None,
                        args: args_map,
                    },
                });
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::List { db_path }),
            })
        }
        ("schedule", "status") => {
            let mut task_id: Option<String> = None;
            let mut db_path: Option<PathBuf> = None;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--task-id" | "--id" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--task-id' requires a non-empty value"));
                        }
                        task_id = Some(trimmed.to_string());
                    }
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule status'"
                        )));
                    }
                }
            }
            let task_id = task_id.ok_or_else(|| {
                CliError::usage("'schedule status' requires --task-id <id>")
            })?;
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::Status { task_id, db_path }),
            })
        }
        ("schedule", "sync") => {
            let mut db_path: Option<PathBuf> = None;
            let mut dry_run = false;
            for (k, v) in flags {
                let val = v.unwrap_or_default();
                match k.as_str() {
                    "--db-path" => {
                        let trimmed = val.trim();
                        if trimmed.is_empty() {
                            return Err(CliError::usage("flag '--db-path' requires a non-empty path"));
                        }
                        db_path = Some(PathBuf::from(trimmed));
                    }
                    "--dry-run" => {
                        dry_run = parse_bool_flag(&val, "--dry-run")?;
                    }
                    other => {
                        return Err(CliError::usage(format!(
                            "unknown flag '{other}' for 'schedule sync'"
                        )));
                    }
                }
            }
            Ok(ParsedInvocation {
                pipe,
                token,
                format,
                watch_parent_pid,
                timeout_ms,
                warnings,
                action: CliAction::Schedule(ScheduleCliAction::Sync { db_path, dry_run }),
            })
        }
        (g, v) => Err(CliError::usage(format!(
            "unknown subcommand '{g} {v}' (expected delegate start | brief | review verdict | thread read | thread send | thread status | thread cancel | thread watch | thread watches | schedule wake | schedule cancel | schedule create | schedule update | schedule enable | schedule disable | schedule delete | schedule run | schedule trigger | schedule list | schedule status | schedule sync)"
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_cli_schedule_spec_flags(
    daily: Option<String>,
    workdays: Option<String>,
    weekly: Option<String>,
    at_time: Option<String>,
    every: Option<String>,
    once: Option<String>,
    cron: Option<String>,
    required: bool,
) -> Result<Option<workbench_core::schedule::ScheduleSpec>, CliError> {
    use workbench_core::schedule::{
        ScheduleSpec, ScheduleWeekday, local_tz_offset_minutes_at, parse_every_duration_minutes,
        parse_hh_mm, parse_local_datetime_to_epoch_ms, parse_weekdays_csv,
    };

    let selector_count = [
        daily.is_some(),
        workdays.is_some(),
        weekly.is_some(),
        every.is_some(),
        once.is_some(),
        cron.is_some(),
    ]
    .into_iter()
    .filter(|&b| b)
    .count();

    if selector_count > 1 {
        return Err(CliError::usage(
            "only one schedule selector (--daily / --workdays / --weekly / --every / --once / --cron) may be specified",
        ));
    }
    if at_time.is_some() && weekly.is_none() {
        return Err(CliError::usage(
            "'--at HH:MM' can only be used together with '--weekly <days>'",
        ));
    }
    if selector_count == 0 {
        if required {
            return Err(CliError::usage(
                "missing schedule selector (--daily / --workdays / --weekly ... --at / --every / --once / --cron)",
            ));
        }
        return Ok(None);
    }

    let spec = if let Some(raw) = daily {
        let (hour, minute) = parse_hh_mm(&raw).map_err(CliError::usage)?;
        ScheduleSpec::Daily { hour, minute }
    } else if let Some(raw) = workdays {
        let (hour, minute) = parse_hh_mm(&raw).map_err(CliError::usage)?;
        ScheduleSpec::Weekly {
            weekdays: vec![
                ScheduleWeekday::Mon,
                ScheduleWeekday::Tue,
                ScheduleWeekday::Wed,
                ScheduleWeekday::Thu,
                ScheduleWeekday::Fri,
            ],
            hour,
            minute,
        }
    } else if let Some(raw_days) = weekly {
        let raw_at = at_time.ok_or_else(|| {
            CliError::usage("'--weekly <days>' requires '--at HH:MM'")
        })?;
        let weekdays = parse_weekdays_csv(&raw_days).map_err(CliError::usage)?;
        let (hour, minute) = parse_hh_mm(&raw_at).map_err(CliError::usage)?;
        ScheduleSpec::Weekly {
            weekdays,
            hour,
            minute,
        }
    } else if let Some(raw) = every {
        let every_minutes = parse_every_duration_minutes(&raw).map_err(CliError::usage)?;
        ScheduleSpec::Interval { every_minutes }
    } else if let Some(raw) = once {
        let now_ms = workbench_core::store::unix_epoch_ms();
        let tz = local_tz_offset_minutes_at(now_ms);
        let run_at_ms = parse_local_datetime_to_epoch_ms(&raw, tz).map_err(CliError::usage)?;
        ScheduleSpec::Once { run_at_ms }
    } else if let Some(raw) = cron {
        ScheduleSpec::Cron { expr: raw }
            .normalized()
            .map_err(CliError::usage)?
    } else {
        unreachable!("selector_count == 1 checked above")
    };

    spec.normalized().map(Some).map_err(CliError::usage)
}

fn parse_bool_flag(raw: &str, flag: &str) -> Result<bool, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        other => Err(CliError::usage(format!(
            "invalid boolean value '{other}' for '{flag}' (expected true or false)"
        ))),
    }
}

fn normalize_thinking_level_flag(raw: &str, flag: &str) -> Result<&'static str, CliError> {
    workbench_core::model::ThinkingLevel::from_code(raw)
        .map(workbench_core::model::ThinkingLevel::code)
        .ok_or_else(|| CliError::usage(format!(
            "invalid thinking level '{}' for '{flag}' (expected off, minimal, low, medium, high, xhigh, max, or ultra)",
            raw.trim()
        )))
}

fn validate_cli_git_ref_flag(raw: &str, flag: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(CliError::usage(format!(
            "invalid value for '{flag}': must be between 1 and 128 characters"
        )));
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.starts_with('.')
        || trimmed.starts_with('~')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.ends_with(".lock")
        || trimmed == "@"
        || trimmed.contains("..")
        || trimmed.contains('\\')
        || trimmed.contains(':')
        || trimmed.contains("//")
        || trimmed.contains("/.")
        || trimmed.contains("@{")
        || trimmed.contains('\0')
        || trimmed.bytes().any(|b| {
            b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'~' | b'^' | b'?' | b'*' | b'[' | b']')
        })
        || trimmed.split('/').any(|seg| {
            seg.is_empty()
                || seg == "."
                || seg == ".."
                || seg.starts_with('.')
                || seg.starts_with('-')
                || seg.ends_with(".lock")
        })
    {
        return Err(CliError::usage(format!(
            "unsafe or invalid git ref '{trimmed}' for '{flag}'"
        )));
    }
    Ok(trimmed.to_string())
}

fn next_flag_value(raw_args: &[String], idx: &mut usize, flag: &str) -> Result<String, CliError> {
    let Some(val) = raw_args.get(*idx + 1) else {
        return Err(CliError::usage(format!("flag '{flag}' requires a value")));
    };
    *idx += 1;
    Ok(val.clone())
}

/// Single-source CLI subcommand help specification (`WO-160`).
/// Drives both top-level `p4d-cli --help` and per-subcommand `<group> [<verb>] --help`,
/// kept synchronized with `workbench_core::context::MANAGED_DELEGATION_SKILL_MD`.
struct CliCommandHelpSpec {
    group: &'static str,
    verb: &'static str,
    summary: &'static str,
    usage_line: &'static str,
    details: &'static str,
}

const CLI_COMMAND_HELP_SPECS: &[CliCommandHelpSpec] = &[
    CliCommandHelpSpec {
        group: "delegate",
        verb: "start",
        summary: "Delegate a child execute or independent read-only review session",
        usage_line: "delegate start [--prompt <text>] [--brief <id>] [--route execute|review] [--execution-delegation-id <id>] [--request-id <id>] [--harness codex|pi|agy|opencode|qwen|kilo|omp|cline] [--model <id>] [--thinking off|minimal|low|medium|high|xhigh|max|ultra] [--workspace <id>] [--host <id>] [--worktree <branch> [--base <ref>]] [--watch [true|false]]",
        details: "Requires at least one of --prompt <text> or --brief <id>.\nOmit --harness/--model/--thinking to use Pocket4D host-configured Execute / Review routes.\n--route review launches an isolated read-only Codex review session bound to --execution-delegation-id (cannot be combined with --worktree).",
    },
    CliCommandHelpSpec {
        group: "brief",
        verb: "read",
        summary: "Read an authorized workspace-scoped task brief by ID",
        usage_line: "brief --id <brief_id>",
        details: "Also accepts 'brief read --id <brief_id>'. Only the brief owner thread, bound child thread, or bound review thread in the same workspace may read it.",
    },
    CliCommandHelpSpec {
        group: "review",
        verb: "verdict",
        summary: "Submit a candidate verification verdict from an assigned read-only review session",
        usage_line: "review verdict --verification-id <id> --status passed|failed --summary <text> [--evidence-json <json>]",
        details: "Registers a candidate verdict during the active review turn. Finalization happens automatically on clean turn completion after verifying workspace fingerprints and read-only isolation.",
    },
    CliCommandHelpSpec {
        group: "context",
        verb: "propose",
        summary: "Submit a durable pinned-fact or metadata-only credential-guide proposal for human approval",
        usage_line: "context propose --json -",
        details: "Reads a UTF-8 JSON object (<= 8192 B) from stdin with kind='fact' (topic_key, scope, fact_kind, content) or kind='credential_guide' (alias, purpose, allowed_actions, usage_hint). Requires Long-Session Optimization enabled on the current thread; never includes plaintext secrets; never blocks waiting for approval.",
    },
    CliCommandHelpSpec {
        group: "thread",
        verb: "read",
        summary: "Read a thread's settled result or paginated message history",
        usage_line: "thread read --thread-id <id|uri> [--host <id>] [--workspace <id>] [--view result|messages] [--at-seq <seq>|--cursor-seq <seq>] [--expected-sha256 <hex>] [--before-seq <seq>] [--after-seq <seq>] [--limit <n>] [--max-bytes <n>]",
        details: "Accepts bare thread IDs or thread:// / p4d://local/threads/ URIs.",
    },
    CliCommandHelpSpec {
        group: "thread",
        verb: "send",
        summary: "Send a follow-up message to an existing thread",
        usage_line: "thread send --thread-id <id|uri> [--host <id>] [--workspace <id>] --message <text>",
        details: "Queues or delivers a follow-up prompt to the specified local or remote thread.",
    },
    CliCommandHelpSpec {
        group: "thread",
        verb: "status",
        summary: "Inspect delegation or thread status",
        usage_line: "thread status [--delegation-id <id>] [--request-id <id>] [--thread-id <id>] [--limit <n>]",
        details: "Queries a single delegation/thread or lists recent delegations up to --limit.",
    },
    CliCommandHelpSpec {
        group: "thread",
        verb: "cancel",
        summary: "Cancel a running delegation or thread",
        usage_line: "thread cancel [--delegation-id <id>] [--request-id <id>] [--thread-id <id|uri>] [--host <id>] [--reason <text>]",
        details: "Requires at least one of --delegation-id, --request-id, or --thread-id.",
    },
    CliCommandHelpSpec {
        group: "thread",
        verb: "watch",
        summary: "Register a durable lifecycle-bound watch on a target thread",
        usage_line: "thread watch --thread-id <id|uri> [--host <id>] [--notify-thread-id <id>] [--delegation-id <id>]",
        details: "Watch stays armed until the target reaches a terminal state; registration returns immediately.",
    },
    CliCommandHelpSpec {
        group: "thread",
        verb: "watches",
        summary: "List active or historical watches",
        usage_line: "thread watches [--thread-id <id>] [--notify-thread-id <id>] [--state <state>] [--include-terminal] [--limit <n>]",
        details: "Lists watches filtered by target, notifier, or state.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "create",
        summary: "Create a local scheduled task",
        usage_line: "schedule create --prompt <text> --workspace <id_or_path> [--name <text>] (--daily HH:MM | --workdays HH:MM | --weekly mon,wed,fri --at HH:MM | --every 15m|2h|1d | --once \"YYYY-MM-DD HH:MM\" | --cron <expr>) [--harness codex|pi|agy|opencode|qwen|kilo|omp|cline] [--model <id>] [--thinking <level>] [--permission <mode>] [--fallback harness[:model[:thinking]]]... [--fallback-on <csv>] [--disabled] [--db-path <path>]",
        details: "Dispatches to live desktop over control pipe when online, or writes offline SQLite + syncs OS scheduler.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "update",
        summary: "Update an existing scheduled task",
        usage_line: "schedule update --task-id <id> [--prompt <text>] [--workspace <id_or_path>] [--name <text>] [--daily|--workdays|--weekly --at|--every|--once|--cron ...] [--harness ...] [--model <id>|--clear-model] [--thinking <level>|--clear-thinking] [--permission <mode>|--clear-permission] [--fallback ...|--clear-fallbacks] [--fallback-on <csv>] [--enabled|--disabled] [--db-path <path>]",
        details: "Updates task fields atomically and reconciles OS scheduler triggers.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "enable",
        summary: "Enable a scheduled task",
        usage_line: "schedule enable --task-id <id> [--db-path <path>]",
        details: "Marks the task enabled and syncs its OS scheduler entry.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "disable",
        summary: "Disable a scheduled task",
        usage_line: "schedule disable --task-id <id> [--db-path <path>]",
        details: "Marks the task disabled and disables its OS scheduler entry.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "delete",
        summary: "Delete a scheduled task",
        usage_line: "schedule delete --task-id <id> [--db-path <path>]",
        details: "Removes the scheduled task from SQLite and unregisters its OS scheduler entry.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "run",
        summary: "Run a scheduled task immediately",
        usage_line: "schedule run --task-id <id> [--db-path <path>] [--headless-only] [--wait-timeout-secs <n>]",
        details: "Dispatches live via desktop when online (version-checked) or runs standalone headless.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "trigger",
        summary: "OS-scheduler trigger entrypoint for a scheduled task",
        usage_line: "schedule trigger --task-id <id> [--db-path <path>] [--run-id <id>] [--force] [--headless-only] [--wait-timeout-secs <n>]",
        details: "Invoked by OS Task Scheduler / launchd / cron.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "wake",
        summary: "Register an asynchronous non-blocking in-session wake timer",
        usage_line: "schedule wake (--after-seconds <N> | --at <RFC3339_OR_LOCAL_TIME>) --message <text> [--thread-id <id>] [--request-id <id>]",
        details: "Persists a one-shot wake timer in SQLite and returns timer_id + next_fire_at_ms immediately without locking ThreadRunState. Always prefer this and finish your turn immediately instead of calling any blocking native schedule tool.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "cancel",
        summary: "Cancel a pending in-session wake timer",
        usage_line: "schedule cancel --timer-id <id> [--reason <text>]",
        details: "Cancels an armed or pending_delivery in-session wake timer owned by the caller or an authorized thread.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "list",
        summary: "List in-session wake timers (or system scheduled tasks)",
        usage_line: "schedule list [--thread-id <id>] [--include-terminal] [--db-path <path>]",
        details: "Inside an active agent session (or with --thread-id / --include-terminal), lists in-session wake timers. With system scheduler credentials or --db-path, lists configured local scheduled tasks.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "status",
        summary: "Inspect a scheduled task and its recent runs",
        usage_line: "schedule status --task-id <id> [--db-path <path>]",
        details: "Returns task configuration and up to 20 recent execution runs.",
    },
    CliCommandHelpSpec {
        group: "schedule",
        verb: "sync",
        summary: "Reconcile SQLite scheduled tasks with the OS scheduler",
        usage_line: "schedule sync [--db-path <path>] [--dry-run]",
        details: "Performs bidirectional OS scheduler synchronization.",
    },
];

fn usage_text() -> String {
    let mut out = String::from(concat!(
        "p4d-cli — local control CLI for 四次元口袋 (Pocket4D / p4d)\n\n",
        "USAGE:\n",
        "  p4d-cli [GLOBAL OPTIONS] <SUBCOMMAND> [OPTIONS]\n",
        "  p4d-cli <SUBCOMMAND> --help\n\n",
        "GLOBAL OPTIONS:\n",
        "  --pipe <name>            Named Pipe or Unix socket path (default: $P4D_CONTROL_PIPE)\n",
        "  --token <hex>            Session bearer token (default: $P4D_SESSION_TOKEN)\n",
        "  --format <json|compact>  Output format (default: json)\n",
        "  --watch-parent-pid <pid> Exit immediately if parent PID terminates (default: $P4D_PARENT_PID)\n",
        "  --timeout-ms <ms>        Pipe connect timeout in ms (default: 5000)\n",
        "  -h, --help               Show this help (or subcommand help)\n",
        "  -V, --version            Show version\n\n",
        "SUBCOMMANDS:\n",
    ));
    for spec in CLI_COMMAND_HELP_SPECS {
        out.push_str("  ");
        out.push_str(spec.usage_line);
        out.push('\n');
    }
    out.push_str(concat!(
        "\nNOTES:\n",
        "  Watch is asynchronous, durable, and lifecycle-bound (stays armed until the target reaches a terminal state\n",
        "  or is explicitly cancelled). Registration returns immediately; no timeout or periodic re-registration is required.\n"
    ));
    out
}

fn subcommand_help_text(group: &str, verb: Option<&str>) -> Option<String> {
    let g = group.trim().to_ascii_lowercase();
    let v = verb.map(|s| s.trim().to_ascii_lowercase());
    let matches: Vec<&CliCommandHelpSpec> = CLI_COMMAND_HELP_SPECS
        .iter()
        .filter(|spec| {
            spec.group == g
                && match v.as_deref() {
                    Some(vb) => spec.verb == vb,
                    None => true,
                }
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    let mut out = String::new();
    for (idx, spec) in matches.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "p4d-cli {} — {}\n\nUSAGE:\n  p4d-cli {}\n\nDETAILS:\n  {}\n",
            if spec.group == "brief" {
                "brief".to_string()
            } else {
                format!("{} {}", spec.group, spec.verb)
            },
            spec.summary,
            spec.usage_line,
            spec.details
        ));
    }
    Some(out)
}

fn print_usage() {
    println!("{}", usage_text());
}

fn arm_parent_exit_watchdog(parent_pid: u32) -> Result<(), CliError> {
    #[cfg(windows)]
    {
        windows_native::spawn_parent_exit_watchdog(parent_pid)
    }
    #[cfg(unix)]
    {
        let pid =
            libc::pid_t::try_from(parent_pid).map_err(|_| CliError::usage("invalid parent PID"))?;
        let alive = move || {
            // SAFETY: a positive PID and signal zero only probe process existence.
            (unsafe { libc::kill(pid, 0) == 0 })
                || std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
        };
        if !alive() {
            std::process::exit(1);
        }
        std::thread::Builder::new()
            .name("cli-parent-watchdog".into())
            .spawn(move || {
                while alive() {
                    std::thread::sleep(Duration::from_millis(250));
                }
                std::process::exit(1);
            })
            .map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("spawn parent watchdog: {err}"))
            })?;
        Ok(())
    }
}

enum PipeRoundtripError {
    /// Failed before opening a connection to the live desktop control pipe (desktop not running /
    /// endpoint unavailable). Safe for schedule commands to fall back to offline SQLite.
    ConnectFailed(CliError),
    /// Failed after opening a connection (write, read, EOF/broken pipe before reply, timeout, or
    /// invalid UTF-8). Callers MUST NOT fall back to offline execution to avoid duplicate dispatch.
    AfterConnect(CliError),
}

impl PipeRoundtripError {
    fn into_cli_error(self) -> CliError {
        match self {
            Self::ConnectFailed(err) | Self::AfterConnect(err) => err,
        }
    }
}

fn send_pipe_line(pipe_name: &str, line: &str, timeout: Duration) -> Result<String, CliError> {
    send_pipe_line_classified(pipe_name, line, timeout).map_err(PipeRoundtripError::into_cli_error)
}

fn send_pipe_line_classified(
    pipe_name: &str,
    line: &str,
    timeout: Duration,
) -> Result<String, PipeRoundtripError> {
    #[cfg(windows)]
    {
        windows_native::roundtrip_pipe_line_classified(pipe_name, line, timeout)
    }
    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(pipe_name).map_err(|err| {
            PipeRoundtripError::ConnectFailed(CliError::runtime(
                EXIT_ERROR,
                format!("control socket '{pipe_name}': {err}"),
            ))
        })?;
        let map_after = |err: std::io::Error| {
            PipeRoundtripError::AfterConnect(CliError::runtime(
                EXIT_ERROR,
                format!("control socket '{pipe_name}' I/O after connect: {err}"),
            ))
        };
        stream.set_write_timeout(Some(timeout)).map_err(map_after)?;
        // Leave room for the server's 10-second control call.
        stream
            .set_read_timeout(Some(timeout + Duration::from_secs(10)))
            .map_err(map_after)?;
        writeln!(stream, "{line}").map_err(map_after)?;
        let mut reply = String::new();
        let n = BufReader::new(stream)
            .read_line(&mut reply)
            .map_err(map_after)?;
        if n == 0 || reply.trim().is_empty() {
            return Err(PipeRoundtripError::AfterConnect(CliError::runtime(
                EXIT_ERROR,
                format!("control socket '{pipe_name}' closed before sending a response"),
            )));
        }
        Ok(reply)
    }
}

#[cfg(windows)]
mod windows_native {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};

    use super::{CliError, EXIT_ERROR, PipeRoundtripError};

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;

    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const OPEN_EXISTING: u32 = 3;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_ANONYMOUS: u32 = 0;

    const ERROR_PIPE_BUSY: u32 = 231;
    const ERROR_BROKEN_PIPE: u32 = 109;
    const ERROR_FILE_NOT_FOUND: u32 = 2;

    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(
            dw_desired_access: u32,
            b_inherit_handle: i32,
            dw_process_id: u32,
        ) -> *mut c_void;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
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
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    struct OwnedHandle(*mut c_void);
    unsafe impl Send for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    pub(super) fn spawn_parent_exit_watchdog(parent_pid: u32) -> Result<(), CliError> {
        let raw = unsafe { OpenProcess(SYNCHRONIZE, 0, parent_pid) };
        if raw.is_null() {
            // Parent already exited before CLI started — exit immediately with zero orphan residue.
            std::process::exit(1);
        }
        let handle = OwnedHandle(raw);
        let initial = unsafe { WaitForSingleObject(handle.0, 0) };
        if initial == WAIT_OBJECT_0 {
            std::process::exit(1);
        }
        std::thread::Builder::new()
            .name("cli-parent-watchdog".to_string())
            .spawn(move || {
                let _keep = handle;
                let _ = unsafe { WaitForSingleObject(_keep.0, INFINITE) };
                std::process::exit(1);
            })
            .map_err(|err| {
                CliError::runtime(EXIT_ERROR, format!("spawn parent exit watchdog: {err}"))
            })?;
        Ok(())
    }

    pub(super) fn roundtrip_pipe_line_classified(
        pipe_name: &str,
        line: &str,
        connect_timeout: Duration,
    ) -> Result<String, PipeRoundtripError> {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let deadline = Instant::now() + connect_timeout;

        let handle = loop {
            let raw = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                    null_mut(),
                )
            };
            if !raw.is_null() && raw != INVALID_HANDLE_VALUE {
                break OwnedHandle(raw);
            }
            let err = unsafe { GetLastError() };
            let now = Instant::now();
            if now >= deadline {
                return Err(PipeRoundtripError::ConnectFailed(CliError::runtime(
                    EXIT_ERROR,
                    format!("failed to connect to control pipe '{pipe_name}' (Win32 error {err})"),
                )));
            }
            if err == ERROR_PIPE_BUSY {
                let wait_ms =
                    u32::try_from((deadline - now).as_millis()).unwrap_or(1000).clamp(1, 500);
                unsafe {
                    let _ = WaitNamedPipeW(wide.as_ptr(), wait_ms);
                }
            } else if err == ERROR_FILE_NOT_FOUND {
                std::thread::sleep(Duration::from_millis(15));
            } else {
                return Err(PipeRoundtripError::ConnectFailed(CliError::runtime(
                    EXIT_ERROR,
                    format!("CreateFileW('{pipe_name}') failed with Win32 error {err}"),
                )));
            }
        };

        let mut payload = line.as_bytes().to_vec();
        if !payload.ends_with(b"\n") {
            payload.push(b'\n');
        }
        let mut remaining: &[u8] = &payload;
        while !remaining.is_empty() {
            let mut written: u32 = 0;
            let len = u32::try_from(remaining.len()).unwrap_or(u32::MAX);
            let ok = unsafe {
                WriteFile(
                    handle.0,
                    remaining.as_ptr().cast(),
                    len,
                    &mut written,
                    null_mut(),
                )
            };
            if ok == 0 || written == 0 {
                let err = unsafe { GetLastError() };
                return Err(PipeRoundtripError::AfterConnect(CliError::runtime(
                    EXIT_ERROR,
                    format!("WriteFile(control pipe) failed with Win32 error {err}"),
                )));
            }
            remaining = &remaining[written as usize..];
        }

        let mut response = Vec::with_capacity(512);
        let mut buf = [0u8; 4096];
        loop {
            let mut read_n: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    handle.0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut read_n,
                    null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE {
                    break;
                }
                return Err(PipeRoundtripError::AfterConnect(CliError::runtime(
                    EXIT_ERROR,
                    format!("ReadFile(control pipe) failed with Win32 error {err}"),
                )));
            }
            if read_n == 0 {
                break;
            }
            let slice = &buf[..read_n as usize];
            if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                response.extend_from_slice(&slice[..pos]);
                break;
            }
            response.extend_from_slice(slice);
        }

        if response.is_empty() {
            return Err(PipeRoundtripError::AfterConnect(CliError::runtime(
                EXIT_ERROR,
                format!("control pipe '{pipe_name}' closed before sending a response"),
            )));
        }

        String::from_utf8(response).map_err(|err| {
            PipeRoundtripError::AfterConnect(CliError::runtime(
                EXIT_ERROR,
                format!("invalid UTF-8 reply: {err}"),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_args(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| (*s).to_string()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn unix_cli_roundtrip_rejects_invalid_bearer() {
        use workbench_core::command::{CoreRuntime, CoreRuntimeConfig};

        let runtime = CoreRuntime::spawn_in_memory(CoreRuntimeConfig::default());
        let path = runtime.control_pipe_name().unwrap();
        let line = r#"{"command":"thread_status","args":{},"token":"invalid"}"#;
        let reply = send_pipe_line(path, line, Duration::from_secs(3)).unwrap();
        let frame: PipeResponseFrame = serde_json::from_str(&reply).unwrap();
        assert_eq!(exit_code_for_status(frame.status_code), EXIT_AUTH);
        assert_eq!(frame.error.as_deref(), Some("invalid_token"));
        runtime.shutdown_sync();
    }

    #[test]
    fn cli_parses_all_five_subcommands_and_global_flags() {
        let parsed = parse_args(&to_args(&[
            "--format",
            "compact",
            "--watch-parent-pid",
            "1234",
            "delegate",
            "start",
            "--request-id",
            "req-1",
            "--prompt",
            "run tests",
            "--harness",
            "pi",
        ]))
        .expect("parse delegate start");
        assert_eq!(parsed.format, OutputFormat::Compact);
        assert_eq!(parsed.watch_parent_pid, Some(1234));
        match parsed.action {
            CliAction::Command {
                command_name,
                request_id,
                args,
            } => {
                assert_eq!(command_name, "delegate_start");
                assert_eq!(request_id.as_deref(), Some("req-1"));
                assert_eq!(args["prompt"], json!("run tests"));
                assert_eq!(args["harness"], json!("pi"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let read = parse_args(&to_args(&[
            "thread",
            "read",
            "--thread-id",
            "thread://thr-1",
            "--view",
            "messages",
            "--before-seq",
            "42",
            "--limit",
            "15",
            "--max-bytes",
            "8192",
        ]))
        .expect("parse thread read");
        match read.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "thread_read");
                assert_eq!(args["thread_id"], json!("thread://thr-1"));
                assert_eq!(args["view"], json!("messages"));
                assert_eq!(args["before_seq"], json!(42));
                assert_eq!(args["limit"], json!(15));
                assert_eq!(args["max_bytes"], json!(8192));
            }
            other => panic!("unexpected thread read action: {other:?}"),
        }

        let read_after = parse_args(&to_args(&[
            "thread",
            "read",
            "--uri",
            "thread://thr-1",
            "--view",
            "messages",
            "--after-seq",
            "10",
        ]))
        .expect("parse thread read with --uri and --after-seq");
        match read_after.action {
            CliAction::Command { args, .. } => {
                assert_eq!(args["thread_id"], json!("thread://thr-1"));
                assert_eq!(args["after_seq"], json!(10));
            }
            other => panic!("unexpected thread read after action: {other:?}"),
        }

        let send = parse_args(&to_args(&[
            "thread",
            "send",
            "--thread-id",
            "thr-2",
            "--message",
            "follow up",
        ]))
        .expect("parse thread send");
        assert!(matches!(
            send.action,
            CliAction::Command {
                command_name: "thread_send",
                ..
            }
        ));

        let status = parse_args(&to_args(&[
            "thread",
            "status",
            "--delegation-id",
            "del-1",
        ]))
        .expect("parse thread status");
        assert!(matches!(
            status.action,
            CliAction::Command {
                command_name: "thread_status",
                ..
            }
        ));

        let cancel = parse_args(&to_args(&[
            "thread",
            "cancel",
            "--delegation-id",
            "del-1",
            "--reason",
            "operator cancelled",
        ]))
        .expect("parse thread cancel");
        assert!(matches!(
            cancel.action,
            CliAction::Command {
                command_name: "thread_cancel",
                ..
            }
        ));
    }

    #[test]
    fn cli_rejects_missing_required_arguments_with_usage_exit_code() {
        let err = parse_args(&to_args(&["delegate", "start"])).unwrap_err();
        assert_eq!(err.exit_code, EXIT_USAGE);
        let err = parse_args(&to_args(&["thread", "cancel"])).unwrap_err();
        assert_eq!(err.exit_code, EXIT_USAGE);
        let err = parse_args(&to_args(&["--format", "yaml", "thread", "status"])).unwrap_err();
        assert_eq!(err.exit_code, EXIT_USAGE);
        let err = parse_args(&to_args(&["thread", "watch"])).unwrap_err();
        assert_eq!(err.exit_code, EXIT_USAGE);
    }

    #[test]
    fn cli_parses_delegate_watch_and_thread_watch_subcommands() {
        assert!(!usage_text().contains("--watch-timeout-ms"));
        assert!(!usage_text().contains("--ttl-ms"));

        let del = parse_args(&to_args(&[
            "delegate",
            "start",
            "--request-id",
            "req-w1",
            "--prompt",
            "audit",
            "--watch",
            "--watch-timeout-ms",
            "30000",
        ]))
        .expect("parse delegate start --watch with deprecated timeout");
        assert_eq!(del.warnings, vec![WATCH_TIMEOUT_DEPRECATION_WARNING]);
        match del.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "delegate_start");
                assert_eq!(args["watch"], json!(true));
                assert!(args.get("watch_timeout_ms").is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Legacy caller passing only `--watch-timeout-ms` implicitly enables lifecycle-bound watch.
        let del_legacy = parse_args(&to_args(&[
            "delegate",
            "start",
            "--request-id",
            "req-w1-legacy",
            "--prompt",
            "audit",
            "--watch-timeout-ms",
            "30000",
        ]))
        .expect("parse legacy timeout-only delegate start");
        assert_eq!(del_legacy.warnings, vec![WATCH_TIMEOUT_DEPRECATION_WARNING]);
        match del_legacy.action {
            CliAction::Command { args, .. } => {
                assert_eq!(args["watch"], json!(true));
                assert!(args.get("watch_timeout_ms").is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Explicit `--watch false` wins even when legacy `--watch-timeout-ms` is also provided.
        let del_false = parse_args(&to_args(&[
            "delegate",
            "start",
            "--request-id",
            "req-w1-false",
            "--prompt",
            "audit",
            "--watch",
            "false",
            "--watch-timeout-ms",
            "30000",
        ]))
        .expect("parse --watch false with deprecated timeout");
        assert_eq!(del_false.warnings, vec![WATCH_TIMEOUT_DEPRECATION_WARNING]);
        match del_false.action {
            CliAction::Command { args, .. } => {
                assert_eq!(args["watch"], json!(false));
                assert!(args.get("watch_timeout_ms").is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let watch = parse_args(&to_args(&[
            "thread",
            "watch",
            "--thread-id",
            "thread://child-1",
            "--notify-thread-id",
            "parent-1",
            "--watch-timeout-ms",
            "15000",
        ]))
        .expect("parse thread watch");
        assert_eq!(watch.warnings, vec![WATCH_TIMEOUT_DEPRECATION_WARNING]);
        match watch.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "thread_watch");
                assert_eq!(args["target_thread_id"], json!("thread://child-1"));
                assert_eq!(args["notify_thread_id"], json!("parent-1"));
                assert!(args.get("timeout_ms").is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let watch_clean = parse_args(&to_args(&[
            "thread",
            "watch",
            "--thread-id",
            "thread://child-1",
            "--notify-thread-id",
            "parent-1",
        ]))
        .expect("parse clean lifecycle-bound thread watch");
        assert!(watch_clean.warnings.is_empty());

        let watches = parse_args(&to_args(&[
            "thread",
            "watches",
            "--thread-id",
            "child-1",
            "--include-terminal",
            "--limit",
            "10",
        ]))
        .expect("parse thread watches");
        match watches.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "thread_watches");
                assert_eq!(args["target_thread_id"], json!("child-1"));
                assert_eq!(args["include_terminal"], json!(true));
                assert_eq!(args["limit"], json!(10));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let remote_delegate = parse_args(&to_args(&[
            "delegate",
            "start",
            "--host",
            "wb-remote-b",
            "--workspace",
            "sws-b-main",
            "--prompt",
            "Run remote build",
            "--request-id",
            "req-remote-1",
            "--watch",
        ]))
        .expect("parse remote delegate start");
        match remote_delegate.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "delegate_start");
                assert_eq!(args["target_host_id"], json!("wb-remote-b"));
                assert_eq!(args["workspace_id"], json!("sws-b-main"));
                assert_eq!(args["request_id"], json!("req-remote-1"));
                assert_eq!(args["watch"], json!(true));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let remote_read = parse_args(&to_args(&[
            "thread",
            "read",
            "--host",
            "wb-remote-b",
            "--workspace",
            "sws-b-main",
            "--thread-id",
            "thr-remote-9",
            "--view",
            "messages",
            "--limit",
            "5",
        ]))
        .expect("parse remote thread read");
        match remote_read.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "thread_read");
                assert_eq!(args["host_id"], json!("wb-remote-b"));
                assert_eq!(args["shared_workspace_id"], json!("sws-b-main"));
                assert_eq!(args["thread_id"], json!("thr-remote-9"));
                assert_eq!(args["view"], json!("messages"));
                assert_eq!(args["limit"], json!(5));
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }

    #[test]
    fn wo_031_workbench_cli_system_instructions_match_real_cli_parser_and_exclude_codexhost() {
        let instructions = workbench_core::harness::workbench_cli_system_instructions();
        assert!(
            !instructions.to_ascii_lowercase().contains("codexhost"),
            "p4d-cli instructions must never reference CodexHost"
        );
        assert!(
            !instructions.contains("GPUI Harness Workbench"),
            "p4d-cli instructions must use Pocket4D branding"
        );
        assert!(
            !instructions.contains("SchrodingerBox"),
            "p4d-cli instructions must use Pocket4D branding"
        );
        assert!(
            !instructions.contains("workbench-cli") && !instructions.contains("sb-cli"),
            "p4d-cli instructions must reference p4d-cli rather than legacy CLI names"
        );
        assert!(instructions.contains("Pocket4D"));
        assert!(instructions.contains("$P4D_CLI_PATH"));
        assert!(instructions.contains("$env:P4D_CLI_PATH"));
        assert!(instructions.contains("p4d://local/threads/"));
        assert!(instructions.contains("Real p4d-cli subcommands:"));
        assert!(
            !instructions.contains("--watch-timeout-ms") && !instructions.contains("--ttl-ms"),
            "WO-151: p4d-cli instructions must omit deprecated watch timeout flags"
        );

        // Verify every documented subcommand and flag in the instructions parses cleanly
        // against the real `p4d-cli` parser.
        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    "--format",
                    "compact",
                    "delegate",
                    "start",
                    "--prompt",
                    "Solve physics problem",
                    "--harness",
                    "pi",
                    "--request-id",
                    "req-031",
                    "--workspace",
                    "ws-1",
                    "--host",
                    "host-b",
                    "--watch",
                    "true",
                    "--watch-timeout-ms",
                    "60000",
                ],
                "delegate_start",
            ),
            (
                &[
                    "thread",
                    "status",
                    "--delegation-id",
                    "del-1",
                    "--request-id",
                    "req-031",
                    "--thread-id",
                    "thr-1",
                    "--limit",
                    "10",
                ],
                "thread_status",
            ),
            (
                &[
                    "thread",
                    "read",
                    "--thread-id",
                    "p4d://local/threads/thr-1",
                    "--view",
                    "result",
                    "--host",
                    "host-b",
                    "--workspace",
                    "ws-1",
                    "--before-seq",
                    "20",
                    "--after-seq",
                    "1",
                    "--limit",
                    "10",
                    "--max-bytes",
                    "4096",
                ],
                "thread_read",
            ),
            (
                &[
                    "thread",
                    "read",
                    "--thread-id",
                    "workbench://local/threads/thr-1",
                    "--view",
                    "result",
                ],
                "thread_read",
            ),
            (
                &[
                    "thread",
                    "send",
                    "--thread-id",
                    "thread://thr-1",
                    "--message",
                    "Continue",
                    "--host",
                    "host-b",
                    "--workspace",
                    "ws-1",
                ],
                "thread_send",
            ),
            (
                &[
                    "thread",
                    "watch",
                    "--thread-id",
                    "thread://thr-1",
                    "--notify-thread-id",
                    "parent-1",
                    "--watch-timeout-ms",
                    "30000",
                    "--delegation-id",
                    "del-1",
                ],
                "thread_watch",
            ),
            (
                &[
                    "thread",
                    "watches",
                    "--thread-id",
                    "thr-1",
                    "--notify-thread-id",
                    "parent-1",
                    "--state",
                    "armed",
                    "--include-terminal",
                    "--limit",
                    "5",
                ],
                "thread_watches",
            ),
            (
                &[
                    "thread",
                    "cancel",
                    "--delegation-id",
                    "del-1",
                    "--request-id",
                    "req-031",
                    "--thread-id",
                    "thread://thr-1",
                    "--host",
                    "host-b",
                    "--reason",
                    "done",
                ],
                "thread_cancel",
            ),
        ];

        for (argv, expected_cmd) in cases {
            let parsed = parse_args(&to_args(argv))
                .unwrap_or_else(|err| panic!("failed to parse documented CLI args {argv:?}: {err}"));
            match parsed.action {
                CliAction::Command { command_name, .. } => {
                    assert_eq!(command_name, *expected_cmd);
                }
                other => panic!("expected command '{expected_cmd}', got {other:?}"),
            }
        }

        // Also assert every subcommand phrase actually appears in the injected instructions.
        for phrase in [
            "delegate start --prompt",
            "--thinking off/minimal/low/medium/high/xhigh/max/ultra",
            "thread status",
            "thread read --thread-id",
            "thread send --thread-id",
            "thread watch --thread-id",
            "thread watches",
            "thread cancel",
            "schedule create --prompt",
            "schedule update --task-id",
            "schedule enable/disable/delete/run/status --task-id",
            "schedule list",
            "schedule sync",
            "--format compact",
            "--help",
        ] {
            assert!(
                instructions.contains(phrase),
                "instructions missing CLI phrase: {phrase}"
            );
        }
    }

    #[test]
    fn wo_058_cli_parses_xhigh_max_and_ultra_thinking_flags() {
        for (input, expected) in [
            ("minimal", "minimal"),
            ("xhigh", "xhigh"),
            ("XHIGH", "xhigh"),
            ("extra_high", "xhigh"),
            ("extra-high", "xhigh"),
            ("max", "max"),
            ("ultra", "ultra"),
            ("ULTRA", "ultra"),
        ] {
            let parsed = parse_args(&to_args(&[
                "delegate",
                "start",
                "--prompt",
                "deep reasoning audit",
                "--harness",
                "codex",
                "--model",
                "gpt-6.3-astra",
                "--thinking",
                input,
                "--request-id",
                "req-wo058",
            ]))
            .unwrap_or_else(|err| panic!("failed to parse --thinking {input}: {err}"));
            match parsed.action {
                CliAction::Command {
                    command_name, args, ..
                } => {
                    assert_eq!(command_name, "delegate_start");
                    assert_eq!(args["thinking_level"], expected);
                }
                other => panic!("unexpected action for --thinking {input}: {other:?}"),
            }
        }
    }

    #[test]
    fn v3_04_and_v3_05_cli_parses_model_thinking_and_pinned_thread_read_flags() {
        let del = parse_args(&to_args(&[
            "delegate",
            "start",
            "--prompt",
            "audit",
            "--harness",
            "codex",
            "--model",
            "gpt-5.3-codex",
            "--thinking",
            "MAX",
            "--request-id",
            "req-cli-m1",
        ]))
        .expect("delegate start with --model and --thinking");
        match del.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "delegate_start");
                assert_eq!(args["model_id"], "gpt-5.3-codex");
                assert_eq!(args["thinking_level"], "max");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let bad_thinking = parse_args(&to_args(&[
            "delegate",
            "start",
            "--prompt",
            "audit",
            "--thinking",
            "turbo",
        ]))
        .expect_err("invalid --thinking must fail");
        assert_eq!(bad_thinking.exit_code, EXIT_USAGE);

        let empty_model = parse_args(&to_args(&[
            "delegate",
            "start",
            "--prompt",
            "audit",
            "--model",
            "   ",
        ]))
        .expect_err("empty --model must fail");
        assert_eq!(empty_model.exit_code, EXIT_USAGE);

        let digest = "a".repeat(64);
        let read_pinned = parse_args(&to_args(&[
            "thread",
            "read",
            "--thread-id",
            "thread://thr-42",
            "--cursor-seq",
            "7",
            "--expected-sha256",
            &digest,
        ]))
        .expect("thread read with --cursor-seq and --expected-sha256");
        match read_pinned.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "thread_read");
                assert_eq!(args["at_seq"], 7);
                assert_eq!(args["expected_sha256"], digest);
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let conflicting_seq = parse_args(&to_args(&[
            "thread",
            "read",
            "--thread-id",
            "thr-42",
            "--at-seq",
            "7",
            "--cursor-seq",
            "8",
        ]))
        .expect_err("conflicting --at-seq and --cursor-seq must fail");
        assert_eq!(conflicting_seq.exit_code, EXIT_USAGE);
    }

    #[test]
    fn v3_07_cli_parses_worktree_and_base_flags_and_rejects_unsafe_refs() {
        let ok = parse_args(&to_args(&[
            "delegate",
            "start",
            "--prompt",
            "work in isolated branch",
            "--worktree",
            "feat/branch-a",
            "--base",
            "main",
            "--request-id",
            "req-wt-cli-1",
        ]))
        .expect("delegate start with --worktree and --base");
        match ok.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "delegate_start");
                assert_eq!(args["worktree"], "feat/branch-a");
                assert_eq!(args["worktree_base_ref"], "main");
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // `--base` without `--worktree` must fail.
        let base_without_wt = parse_args(&to_args(&[
            "delegate",
            "start",
            "--prompt",
            "orphan base",
            "--base",
            "main",
        ]))
        .expect_err("--base without --worktree must fail");
        assert_eq!(base_without_wt.exit_code, EXIT_USAGE);

        // Git option injection (`-*`), path traversal (`..`), and absolute paths must be hard-rejected.
        for bad_ref in [
            "--upload-pack=evil",
            "-b",
            "../escape",
            r"C:\Windows\System32",
            "/etc/passwd",
            "feat/a..b",
            "feat/bad\\name",
            "branch with spaces",
            "   ",
        ] {
            let err = parse_args(&to_args(&[
                "delegate",
                "start",
                "--prompt",
                "inject",
                &format!("--worktree={bad_ref}"),
            ]))
            .expect_err(&format!("unsafe --worktree={bad_ref} must fail"));
            assert_eq!(err.exit_code, EXIT_USAGE);

            let base_err = parse_args(&to_args(&[
                "delegate",
                "start",
                "--prompt",
                "inject",
                "--worktree",
                "safe-branch",
                &format!("--base={bad_ref}"),
            ]))
            .expect_err(&format!("unsafe --base={bad_ref} must fail"));
            assert_eq!(base_err.exit_code, EXIT_USAGE);
        }
    }

    #[test]
    fn wo_155_p4d_env_primary_and_legacy_sb_workbench_fallbacks() {
        assert_eq!(
            resolve_env_value(Some("p4d-pipe"), Some("sb-pipe"), Some("legacy-pipe")).as_deref(),
            Some("p4d-pipe")
        );
        assert_eq!(
            resolve_env_value(Some("  "), Some("sb-pipe"), Some("legacy-pipe")).as_deref(),
            Some("sb-pipe")
        );
        assert_eq!(
            resolve_env_value(None, Some("  "), Some("legacy-pipe")).as_deref(),
            Some("legacy-pipe")
        );
        assert_eq!(
            resolve_env_value(None, None, Some(" legacy-tok ")).as_deref(),
            Some("legacy-tok")
        );
        assert_eq!(resolve_env_value(None, None, Some("   ")), None);
        assert_eq!(resolve_env_value(None, None, None), None);
    }

    #[test]
    fn wo_159_cli_parses_schedule_subcommands_and_flags() {
        let trig = parse_args(&to_args(&[
            "schedule",
            "trigger",
            "--task-id",
            "sched-daily-1",
            "--db-path",
            r"C:\data\workbench.db",
            "--force",
            "--headless-only",
            "--wait-timeout-secs",
            "300",
            "--format",
            "compact",
        ]))
        .expect("parse schedule trigger");
        assert_eq!(trig.format, OutputFormat::Compact);
        assert_eq!(
            trig.action,
            CliAction::Schedule(ScheduleCliAction::Trigger {
                task_id: "sched-daily-1".into(),
                db_path: Some(PathBuf::from(r"C:\data\workbench.db")),
                run_id: None,
                force: true,
                headless_only: true,
                wait_timeout_secs: 300,
            })
        );

        let missing_id = parse_args(&to_args(&["schedule", "trigger"]))
            .expect_err("schedule trigger without --task-id must fail");
        assert_eq!(missing_id.exit_code, EXIT_USAGE);

        let list = parse_args(&to_args(&["schedule", "list"])).expect("parse schedule list");
        assert_eq!(
            list.action,
            CliAction::Schedule(ScheduleCliAction::List { db_path: None })
        );

        let status = parse_args(&to_args(&[
            "schedule",
            "status",
            "--task-id",
            "sched-1",
        ]))
        .expect("parse schedule status");
        assert_eq!(
            status.action,
            CliAction::Schedule(ScheduleCliAction::Status {
                task_id: "sched-1".into(),
                db_path: None,
            })
        );

        let sync = parse_args(&to_args(&["schedule", "sync", "--dry-run"]))
            .expect("parse schedule sync");
        assert_eq!(
            sync.action,
            CliAction::Schedule(ScheduleCliAction::Sync {
                db_path: None,
                dry_run: true,
            })
        );
    }

    /// Minimal faithful Bash word splitter supporting `'...'` (with `'\''`) and ANSI-C `$'...'`.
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
                i += 1; // closing quote
            } else if ch == '\'' {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    cur.push(chars[i]);
                    i += 1;
                }
                i += 1; // closing quote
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

    /// Minimal faithful PowerShell word splitter supporting `'...'` (with `''`) and `"..."` (with `` ` `` escapes).
    fn split_powershell_words(cmd: &str) -> Vec<String> {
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
            } else if ch == '\'' {
                in_word = true;
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\'' {
                        if i + 1 < chars.len() && chars[i + 1] == '\'' {
                            cur.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        cur.push(chars[i]);
                        i += 1;
                    }
                }
            } else if ch == '"' {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '`' && i + 1 < chars.len() {
                        i += 1;
                        match chars[i] {
                            'n' => cur.push('\n'),
                            'r' => cur.push('\r'),
                            't' => cur.push('\t'),
                            '`' => cur.push('`'),
                            '"' => cur.push('"'),
                            '$' => cur.push('$'),
                            other => cur.push(other),
                        }
                    } else {
                        cur.push(chars[i]);
                    }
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
    fn wo_223_cli_parses_full_schedule_management_commands_and_matches_formatter_output() {
        use workbench_core::model::{HarnessKind, ThinkingLevel};
        use workbench_core::schedule::{
            CliShellKind, ScheduleSpec, ScheduleWeekday, ScheduledTaskDraft,
            ScheduledTaskFallbackTarget, ScheduledTaskFallbackTrigger,
            format_scheduled_task_cli_command_with_tz, local_civil_to_epoch_ms,
            local_tz_offset_minutes_at,
        };

        // 1. Parse create with fallbacks & fallback-on & --disabled
        let created = parse_args(&to_args(&[
            "schedule",
            "create",
            "--prompt",
            "每日巡检日志",
            "--workspace",
            "ws-alpha",
            "--name",
            "早间巡检",
            "--workdays",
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
            "--fallback",
            "codex:gpt-5.3-codex:medium",
            "--fallback-on",
            "rate_limit,quota_exhausted",
            "--disabled",
        ]))
        .expect("parse schedule create");
        match created.action {
            CliAction::Schedule(ScheduleCliAction::Create {
                prompt,
                workspace,
                name,
                spec,
                harness,
                model_id,
                thinking_level,
                permission_mode,
                fallback_models,
                fallback_triggers,
                enabled,
                ..
            }) => {
                assert_eq!(prompt, "每日巡检日志");
                assert_eq!(workspace, "ws-alpha");
                assert_eq!(name.as_deref(), Some("早间巡检"));
                assert_eq!(harness, HarnessKind::Agy);
                assert_eq!(model_id.as_deref(), Some("gemini-4-neon"));
                assert_eq!(thinking_level, Some(ThinkingLevel::High));
                assert_eq!(permission_mode.as_deref(), Some("plan"));
                assert_eq!(fallback_models.len(), 2);
                assert_eq!(
                    fallback_triggers,
                    vec![
                        ScheduledTaskFallbackTrigger::RateLimit,
                        ScheduledTaskFallbackTrigger::QuotaExhausted,
                    ]
                );
                assert!(!enabled);
                assert_eq!(
                    spec,
                    ScheduleSpec::Weekly {
                        weekdays: vec![
                            ScheduleWeekday::Mon,
                            ScheduleWeekday::Tue,
                            ScheduleWeekday::Wed,
                            ScheduleWeekday::Thu,
                            ScheduleWeekday::Fri,
                        ],
                        hour: 9,
                        minute: 0,
                    }
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // 2. Reject invalid schedule combinations and invalid dates
        assert_eq!(
            parse_args(&to_args(&[
                "schedule",
                "create",
                "--prompt",
                "x",
                "--workspace",
                "ws-1",
                "--daily",
                "09:00",
                "--every",
                "15m",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );
        assert_eq!(
            parse_args(&to_args(&[
                "schedule",
                "create",
                "--prompt",
                "x",
                "--workspace",
                "ws-1",
                "--weekly",
                "mon,fri",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );
        assert_eq!(
            parse_args(&to_args(&[
                "schedule",
                "create",
                "--prompt",
                "x",
                "--workspace",
                "ws-1",
                "--once",
                "2027-02-29 09:00",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );
        assert_eq!(
            parse_args(&to_args(&[
                "schedule",
                "update",
                "--task-id",
                "sched-1",
                "--clear-fallbacks",
                "--fallback",
                "codex",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );
        for conflicting in [
            vec!["schedule", "update", "--task-id", "sched-1", "--clear-model", "--model", "gpt-5.3"],
            vec!["schedule", "update", "--task-id", "sched-1", "--clear-thinking", "--thinking", "high"],
            vec!["schedule", "update", "--task-id", "sched-1", "--clear-permission", "--permission", "plan"],
            vec!["schedule", "update", "--task-id", "sched-1", "--enabled", "--disabled"],
        ] {
            assert_eq!(
                parse_args(&to_args(&conflicting)).unwrap_err().exit_code,
                EXIT_USAGE,
                "expected usage conflict for {conflicting:?}"
            );
        }

        // 3. Parse update/enable/disable/delete/run
        assert!(matches!(
            parse_args(&to_args(&[
                "schedule",
                "update",
                "--task-id",
                "sched-1",
                "--every",
                "2h",
                "--clear-fallbacks",
            ]))
            .unwrap()
            .action,
            CliAction::Schedule(ScheduleCliAction::Update {
                clear_fallbacks: true,
                spec: Some(ScheduleSpec::Interval { every_minutes: 120 }),
                ..
            })
        ));
        assert!(matches!(
            parse_args(&to_args(&["schedule", "enable", "--task-id", "sched-1"]))
                .unwrap()
                .action,
            CliAction::Schedule(ScheduleCliAction::Enable { .. })
        ));
        assert!(matches!(
            parse_args(&to_args(&["schedule", "disable", "--task-id", "sched-1"]))
                .unwrap()
                .action,
            CliAction::Schedule(ScheduleCliAction::Disable { .. })
        ));
        assert!(matches!(
            parse_args(&to_args(&["schedule", "delete", "--task-id", "sched-1"]))
                .unwrap()
                .action,
            CliAction::Schedule(ScheduleCliAction::Delete { .. })
        ));
        assert!(matches!(
            parse_args(&to_args(&["schedule", "run", "--task-id", "sched-1"]))
                .unwrap()
                .action,
            CliAction::Schedule(ScheduleCliAction::Run { .. })
        ));

        // 4. End-to-end syntax consistency: format_scheduled_task_cli_command -> shell unquote -> parse_args
        let now = workbench_core::store::unix_epoch_ms();
        let tz = local_tz_offset_minutes_at(now);
        let drafts = vec![
            (
                None,
                ScheduledTaskDraft {
                    id: None,
                    workspace_id: "ws-core".into(),
                    name: "晨报 'Daily'".into(),
                    prompt: "第一行 $PATH\n第二行 \"核对\" & '输出'".into(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-4-neon".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    permission_mode: Some("plan".into()),
                    fallback_models: vec![ScheduledTaskFallbackTarget {
                        harness: HarnessKind::Pi,
                        model_id: Some("office/cpa/gpt-6.3-astra".into()),
                        thinking_level: Some(ThinkingLevel::Max),
                    }],
                    fallback_triggers: vec![
                        ScheduledTaskFallbackTrigger::RateLimit,
                        ScheduledTaskFallbackTrigger::Unavailable,
                    ],
                    spec: ScheduleSpec::Weekly {
                        weekdays: vec![ScheduleWeekday::Mon, ScheduleWeekday::Wed, ScheduleWeekday::Fri],
                        hour: 18,
                        minute: 30,
                    },
                    enabled: false,
                },
            ),
            (
                Some("sched-edit-99"),
                ScheduledTaskDraft {
                    id: Some("sched-edit-99".into()),
                    workspace_id: "ws-core".into(),
                    name: "每2小时巡检".into(),
                    prompt: "检查服务健康状态".into(),
                    harness: HarnessKind::Codex,
                    model_id: Some("gpt-5.3-codex".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    permission_mode: Some("codex-auto".into()),
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Cron {
                        expr: "0 9 1 * 1".into(),
                    },
                    enabled: true,
                },
            ),
            (
                Some("sched-clear-all"),
                ScheduledTaskDraft {
                    id: Some("sched-clear-all".into()),
                    workspace_id: "ws-core".into(),
                    name: "清空全部可选字段并重新启用".into(),
                    prompt: "恢复默认模型与权限".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Daily { hour: 8, minute: 0 },
                    enabled: true,
                },
            ),
            (
                None,
                ScheduledTaskDraft {
                    id: None,
                    workspace_id: "ws-core".into(),
                    name: "单次复核".into(),
                    prompt: "复核发布单".into(),
                    harness: HarnessKind::Pi,
                    model_id: None,
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Once {
                        run_at_ms: local_civil_to_epoch_ms(2028, 2, 29, 10, 15, tz),
                    },
                    enabled: true,
                },
            ),
        ];

        for (edit_id, draft) in drafts {
            let norm = draft.normalized().expect("normalize draft");
            for shell in [CliShellKind::PowerShell, CliShellKind::Bash] {
                let rendered = format_scheduled_task_cli_command_with_tz(&norm, edit_id, shell, tz);
                let words = match shell {
                    CliShellKind::PowerShell => split_powershell_words(&rendered),
                    CliShellKind::Bash => split_bash_words(&rendered),
                };
                assert_eq!(words[0], "p4d-cli");
                let parsed = parse_args(&words[1..]).unwrap_or_else(|err| {
                    panic!("formatter output failed parse_args ({shell:?}): {rendered}\nerr={err}")
                });
                match (edit_id, parsed.action) {
                    (
                        None,
                        CliAction::Schedule(ScheduleCliAction::Create {
                            prompt,
                            workspace,
                            name,
                            spec,
                            harness,
                            model_id,
                            thinking_level,
                            permission_mode,
                            fallback_models,
                            enabled,
                            ..
                        }),
                    ) => {
                        assert_eq!(prompt, norm.prompt);
                        assert_eq!(workspace, norm.workspace_id);
                        assert_eq!(name.as_deref(), Some(norm.name.as_str()));
                        assert_eq!(spec, norm.spec);
                        assert_eq!(harness, norm.harness);
                        assert_eq!(model_id, norm.model_id);
                        assert_eq!(thinking_level, norm.thinking_level);
                        assert_eq!(permission_mode, norm.permission_mode);
                        assert_eq!(fallback_models, norm.fallback_models);
                        assert_eq!(enabled, norm.enabled);
                    }
                    (
                        Some(expected_id),
                        CliAction::Schedule(ScheduleCliAction::Update {
                            task_id,
                            prompt,
                            workspace,
                            name,
                            spec,
                            harness,
                            model_id,
                            clear_model,
                            thinking_level,
                            clear_thinking,
                            permission_mode,
                            clear_permission,
                            clear_fallbacks,
                            enabled,
                            ..
                        }),
                    ) => {
                        assert_eq!(task_id, expected_id);
                        assert_eq!(prompt.as_deref(), Some(norm.prompt.as_str()));
                        assert_eq!(workspace.as_deref(), Some(norm.workspace_id.as_str()));
                        assert_eq!(name.as_deref(), Some(norm.name.as_str()));
                        assert_eq!(spec, Some(norm.spec.clone()));
                        assert_eq!(harness, Some(norm.harness));
                        assert_eq!(model_id, norm.model_id);
                        assert_eq!(clear_model, norm.model_id.is_none());
                        assert_eq!(thinking_level, norm.thinking_level);
                        assert_eq!(clear_thinking, norm.thinking_level.is_none());
                        assert_eq!(permission_mode, norm.permission_mode);
                        assert_eq!(clear_permission, norm.permission_mode.is_none());
                        assert_eq!(clear_fallbacks, norm.fallback_models.is_empty());
                        assert_eq!(enabled, Some(norm.enabled));
                    }
                    other => panic!("unexpected parsed action for {rendered}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn wo160_t01_online_schedule_endpoint_rejects_legacy_v22_schema_version_for_all_commands() {
        use workbench_core::schedule::{
            ScheduleEndpointFile, schedule_endpoint_path_for_db, write_schedule_endpoint_file,
        };
        use workbench_core::store::schema::CURRENT_SCHEMA_VERSION;
        use workbench_core::store::unix_epoch_ms;

        let dir = std::env::temp_dir().join(format!(
            "p4d-cli-wo160-ver-{}-{}",
            std::process::id(),
            unix_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("workbench.db");
        let ep_path = schedule_endpoint_path_for_db(&db_path);

        // 1. Live legacy v22 desktop endpoint (schema_version: None) -> hard error (NO offline fallback).
        write_schedule_endpoint_file(
            &ep_path,
            &ScheduleEndpointFile {
                pid: std::process::id(),
                pipe_name: r"\\.\pipe\legacy-v22-test".to_string(),
                token: "b".repeat(64),
                db_path: db_path.to_string_lossy().into_owned(),
                started_at_ms: unix_epoch_ms(),
                schema_version: None,
            },
        )
        .unwrap();

        let err = resolve_online_schedule_endpoint(None, None, Some(&db_path))
            .expect_err("legacy v22 desktop endpoint must fail pre-check");
        assert!(
            err.message.contains("schema_version_mismatch"),
            "expected schema_version_mismatch, got: {}",
            err.message
        );
        // Explicit --pipe matching the same legacy endpoint is also rejected before sending writes.
        let err_explicit = resolve_online_schedule_endpoint(
            Some(r"\\.\pipe\legacy-v22-test"),
            Some(&"b".repeat(64)),
            Some(&db_path),
        )
        .expect_err("explicit pipe matching legacy endpoint must fail pre-check");
        assert!(err_explicit.message.contains("schema_version_mismatch"));

        // 2. Compatible v23 desktop endpoint -> resolves cleanly to Ok(Some((pipe, token))).
        write_schedule_endpoint_file(
            &ep_path,
            &ScheduleEndpointFile {
                pid: std::process::id(),
                pipe_name: r"\\.\pipe\v23-desktop-test".to_string(),
                token: "c".repeat(64),
                db_path: db_path.to_string_lossy().into_owned(),
                started_at_ms: unix_epoch_ms(),
                schema_version: Some(CURRENT_SCHEMA_VERSION),
            },
        )
        .unwrap();
        let resolved = resolve_online_schedule_endpoint(None, None, Some(&db_path))
            .expect("compatible v23 endpoint resolves")
            .expect("endpoint present");
        assert_eq!(resolved.0, r"\\.\pipe\v23-desktop-test");

        // 3. No live endpoint -> Ok(None) (safe to run offline / headless).
        std::fs::remove_file(&ep_path).unwrap();
        assert_eq!(
            resolve_online_schedule_endpoint(None, None, Some(&db_path)).unwrap(),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wo160_phase3_cli_single_source_help_and_new_subcommands() {
        // 1. Single-source top-level and per-subcommand `--help`.
        let top = usage_text();
        assert!(top.contains("--route execute|review"));
        assert!(top.contains("--brief <id>"));
        assert!(top.contains("--execution-delegation-id <id>"));
        assert!(top.contains("brief --id <brief_id>"));
        assert!(top.contains("review verdict --verification-id <id>"));
        assert!(!top.contains("--watch-timeout-ms"));
        assert!(!top.contains("--ttl-ms"));

        let del_help = parse_args(&to_args(&["delegate", "start", "--help"])).unwrap();
        match del_help.action {
            CliAction::SubcommandHelp(text) => {
                assert!(text.contains("delegate start"));
                assert!(text.contains("--route execute|review"));
                assert!(text.contains("--brief <id>"));
            }
            other => panic!("expected SubcommandHelp, got {other:?}"),
        }

        let brief_help = parse_args(&to_args(&["brief", "--help"])).unwrap();
        assert!(matches!(brief_help.action, CliAction::SubcommandHelp(ref t) if t.contains("brief --id")));

        let rev_help = parse_args(&to_args(&["review", "verdict", "--help"])).unwrap();
        assert!(matches!(rev_help.action, CliAction::SubcommandHelp(ref t) if t.contains("--verification-id")));

        // 2. `delegate start --brief <id>` without `--prompt` + `--route review --execution-delegation-id`.
        let del_brief_only = parse_args(&to_args(&[
            "delegate",
            "start",
            "--route",
            "review",
            "--brief",
            "brief-123",
            "--execution-delegation-id",
            "del-exec-99",
            "--request-id",
            "req-rev-1",
        ]))
        .expect("delegate start with --brief alone must parse");
        match del_brief_only.action {
            CliAction::Command {
                command_name,
                request_id,
                args,
            } => {
                assert_eq!(command_name, "delegate_start");
                assert_eq!(request_id.as_deref(), Some("req-rev-1"));
                assert_eq!(args["route"], json!("review"));
                assert_eq!(args["brief_id"], json!("brief-123"));
                assert_eq!(args["execution_delegation_id"], json!("del-exec-99"));
                assert!(args.get("prompt").is_none());
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // Invalid --route rejected with EXIT_USAGE.
        assert_eq!(
            parse_args(&to_args(&[
                "delegate",
                "start",
                "--prompt",
                "x",
                "--route",
                "turbo",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );

        // 3. `brief --id <id>` and `brief read --id <id>`.
        for argv in [
            vec!["brief", "--id", "brief-42"],
            vec!["brief", "read", "--id", "brief-42"],
        ] {
            let parsed = parse_args(&to_args(&argv)).expect("parse brief");
            match parsed.action {
                CliAction::Command {
                    command_name, args, ..
                } => {
                    assert_eq!(command_name, "brief_read");
                    assert_eq!(args["brief_id"], json!("brief-42"));
                }
                other => panic!("unexpected brief action: {other:?}"),
            }
        }
        assert_eq!(
            parse_args(&to_args(&["brief"])).unwrap_err().exit_code,
            EXIT_USAGE
        );

        // 4. `review verdict` valid & invalid cases.
        let verdict = parse_args(&to_args(&[
            "review",
            "verdict",
            "--verification-id",
            "ver-7",
            "--status",
            "passed",
            "--summary",
            "clean diff",
            "--evidence-json",
            r#"{"files":2}"#,
        ]))
        .expect("parse review verdict");
        match verdict.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "review_submit_verdict");
                assert_eq!(args["verification_id"], json!("ver-7"));
                assert_eq!(args["status"], json!("passed"));
                assert_eq!(args["summary"], json!("clean diff"));
                assert_eq!(args["evidence_json"], json!(r#"{"files":2}"#));
            }
            other => panic!("unexpected review verdict action: {other:?}"),
        }
        assert_eq!(
            parse_args(&to_args(&[
                "review",
                "verdict",
                "--verification-id",
                "ver-7",
                "--status",
                "unchecked",
                "--summary",
                "cannot submit unchecked manually",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );

        // 5. Synchronization check with `MANAGED_DELEGATION_SKILL_MD`.
        let skill = workbench_core::context::MANAGED_DELEGATION_SKILL_MD;
        for phrase in [
            "p4d-cli delegate start",
            "--route execute|review",
            "--brief BRIEF_ID",
            "--execution-delegation-id ID",
            "p4d-cli brief --id BRIEF_ID",
            "p4d-cli review verdict --verification-id ID --status passed|failed --summary TEXT",
            "--worktree BRANCH [--base REF]",
        ] {
            assert!(
                skill.contains(phrase),
                "MANAGED_DELEGATION_SKILL_MD missing CLI phrase: {phrase}"
            );
        }
    }

    #[test]
    fn wo164_cli_context_propose_parsing_validation_and_forbidden_subcommands() {
        // 1. Single-source help & top-level usage include `context propose --json -`.
        let top = usage_text();
        assert!(top.contains("context propose --json -"));
        let help = parse_args(&to_args(&["context", "propose", "--help"])).unwrap();
        match help.action {
            CliAction::SubcommandHelp(text) => {
                assert!(text.contains("context propose"));
                assert!(text.contains("--json -"));
                assert!(text.contains("topic_key"));
            }
            other => panic!("expected SubcommandHelp, got {other:?}"),
        }

        // 2. Valid stdin JSON proposals (fact + credential_guide) & inline JSON.
        let fact_stdin = r#"{"kind":"fact","topic_key":"dev.api.port","fact_kind":"task_constraint","content":"端口固定 8080","suggested_scope":"thread","request_id":"req-cli-1"}"#;
        let parsed_fact = parse_args_with_stdin(
            &to_args(&["context", "propose", "--json", "-"]),
            Some(fact_stdin),
        )
        .expect("parse fact proposal from stdin");
        match parsed_fact.action {
            CliAction::Command {
                command_name,
                request_id,
                args,
            } => {
                assert_eq!(command_name, "context_propose");
                assert_eq!(request_id.as_deref(), Some("req-cli-1"));
                assert_eq!(args["kind"], json!("fact"));
                assert_eq!(args["topic_key"], json!("dev.api.port"));
                assert_eq!(args["suggested_scope"], json!("thread"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let cred_stdin = r#"{"kind":"credential_guide","alias":"gh-prod","purpose":"发布鉴权","allowed_actions":["read"],"usage_hint":"读取 $GH_TOKEN"}"#;
        let parsed_cred = parse_args_with_stdin(
            &to_args(&["context", "propose", "--json", "-"]),
            Some(cred_stdin),
        )
        .expect("parse credential guide proposal from stdin");
        match parsed_cred.action {
            CliAction::Command {
                command_name,
                request_id,
                args,
            } => {
                assert_eq!(command_name, "context_propose");
                assert!(
                    request_id.as_deref().is_some_and(|s| !s.is_empty()),
                    "missing request_id should auto-generate"
                );
                assert_eq!(args["kind"], json!("credential_guide"));
                assert_eq!(args["alias"], json!("gh-prod"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        let parsed_inline = parse_args(&to_args(&[
            "context",
            "propose",
            "--json",
            r#"{"kind":"fact","topic_key":"ci.os","fact_kind":"task_constraint","content":"Windows only","suggested_scope":"project"}"#,
        ]))
        .expect("parse inline JSON proposal");
        assert!(matches!(
            parsed_inline.action,
            CliAction::Command {
                command_name: "context_propose",
                ..
            }
        ));

        // 3. Forbidden write/approval subcommands strictly rejected with EXIT_USAGE.
        for verb in ["approve", "edit", "revoke", "resolve", "force"] {
            let err = parse_args(&to_args(&["context", verb])).unwrap_err();
            assert_eq!(err.exit_code, EXIT_USAGE, "context {verb} must fail with EXIT_USAGE");
            assert!(
                err.message.contains("forbidden"),
                "context {verb} error should mention forbidden, got: {}",
                err.message
            );
        }

        // 4. Forbidden flags and forbidden JSON privilege/scope fields rejected.
        for bad_flag in [
            "--db-path",
            "--thread-id",
            "--project-id",
            "--host",
            "--auto-approve",
        ] {
            let err = parse_args_with_stdin(
                &to_args(&["context", "propose", "--json", "-", bad_flag, "x"]),
                Some(fact_stdin),
            )
            .unwrap_err();
            assert_eq!(err.exit_code, EXIT_USAGE, "flag {bad_flag} must be rejected");
        }
        for bad_field in [
            "db_path",
            "thread_id",
            "caller_thread_id",
            "project_id",
            "workspace_id",
            "host_id",
            "target_host_id",
            "auto_approve",
            "force",
        ] {
            let payload = format!(
                r#"{{"kind":"fact","topic_key":"k","fact_kind":"task_constraint","content":"c","{bad_field}":"injected"}}"#
            );
            let err = parse_args_with_stdin(
                &to_args(&["context", "propose", "--json", "-"]),
                Some(&payload),
            )
            .unwrap_err();
            assert_eq!(
                err.exit_code, EXIT_USAGE,
                "JSON field {bad_field} must be rejected"
            );
        }

        // 5. Oversized payload (> MAX_PROPOSAL_REQUEST_BYTES = 8192 B) rejected.
        let huge = format!(
            r#"{{"kind":"fact","topic_key":"k","fact_kind":"task_constraint","content":"{}"}}"#,
            "A".repeat(workbench_core::context::MAX_PROPOSAL_REQUEST_BYTES + 16)
        );
        let err_huge = parse_args_with_stdin(
            &to_args(&["context", "propose", "--json", "-"]),
            Some(&huge),
        )
        .unwrap_err();
        assert_eq!(err_huge.exit_code, EXIT_USAGE);
        assert!(err_huge.message.contains("proposal_too_large"));

        // 6. Managed skill doc stays synced with `p4d-cli context propose --json -`.
        assert!(
            workbench_core::context::MANAGED_DELEGATION_SKILL_MD
                .contains("p4d-cli context propose --json -")
        );
    }

    #[test]
    fn wo192_cli_parses_schedule_wake_list_and_cancel() {
        // 1. `schedule wake --after-seconds` with optional `--thread-id` & `--request-id`.
        let parsed_after = parse_args(&to_args(&[
            "schedule",
            "wake",
            "--after-seconds",
            "180",
            "--message",
            "检查 CI 构建结果",
            "--thread-id",
            "thr-42",
            "--request-id",
            "req-wake-1",
        ]))
        .expect("parse schedule wake --after-seconds");
        match parsed_after.action {
            CliAction::Command {
                command_name,
                request_id,
                args,
            } => {
                assert_eq!(command_name, "schedule_wake");
                assert_eq!(request_id.as_deref(), Some("req-wake-1"));
                assert_eq!(args["after_seconds"], json!(180));
                assert_eq!(args["message"], json!("检查 CI 构建结果"));
                assert_eq!(args["thread_id"], json!("thr-42"));
                assert_eq!(args["request_id"], json!("req-wake-1"));
            }
            other => panic!("unexpected action: {other:?}"),
        }

        // 2. `schedule wake --at` supports RFC3339 & local HH:MM / datetime formats.
        for at_val in [
            "2026-12-31T14:30:00+08:00",
            "2026-12-31T06:30:00Z",
            "2026-12-31 14:30",
            "14:30",
        ] {
            let parsed_at = parse_args(&to_args(&[
                "schedule",
                "wake",
                "--at",
                at_val,
                "--message",
                "定点复查",
            ]))
            .unwrap_or_else(|e| panic!("failed to parse --at '{at_val}': {e}"));
            match parsed_at.action {
                CliAction::Command {
                    command_name, args, ..
                } => {
                    assert_eq!(command_name, "schedule_wake");
                    assert_eq!(args["at"], json!(at_val));
                    assert_eq!(args["message"], json!("定点复查"));
                    assert!(!args.contains_key("after_seconds"));
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        // 3. Invalid `schedule wake` flag combinations rejected with EXIT_USAGE.
        for bad_args in [
            &["schedule", "wake", "--message", "missing time"][..],
            &[
                "schedule",
                "wake",
                "--after-seconds",
                "60",
                "--at",
                "14:30",
                "--message",
                "both modes",
            ][..],
            &["schedule", "wake", "--after-seconds", "0", "--message", "zero"][..],
            &["schedule", "wake", "--at", "not-a-timestamp", "--message", "bad"][..],
            &["schedule", "wake", "--after-seconds", "30"][..],
        ] {
            let err = parse_args(&to_args(bad_args)).unwrap_err();
            assert_eq!(
                err.exit_code, EXIT_USAGE,
                "expected EXIT_USAGE for {bad_args:?}"
            );
        }

        // 4. `schedule list` with `--thread-id` / `--include-terminal` routes to `schedule_wake_list`;
        //    plain `schedule list` preserves WO-159 `ScheduleCliAction::List`.
        let list_timers = parse_args(&to_args(&[
            "schedule",
            "list",
            "--thread-id",
            "thr-42",
            "--include-terminal",
        ]))
        .expect("parse schedule list --thread-id --include-terminal");
        match list_timers.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "schedule_wake_list");
                assert_eq!(args["thread_id"], json!("thr-42"));
                assert_eq!(args["include_terminal"], json!(true));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            parse_args(&to_args(&[
                "schedule",
                "list",
                "--thread-id",
                "thr-42",
                "--db-path",
                "x.db",
            ]))
            .unwrap_err()
            .exit_code,
            EXIT_USAGE
        );
        let plain_list = parse_args(&to_args(&["schedule", "list"])).unwrap();
        assert_eq!(
            plain_list.action,
            CliAction::Schedule(ScheduleCliAction::List { db_path: None })
        );

        // 5. `schedule cancel --timer-id`.
        let parsed_cancel = parse_args(&to_args(&[
            "schedule",
            "cancel",
            "--timer-id",
            "tmr-99",
            "--reason",
            "任务已完成",
        ]))
        .expect("parse schedule cancel");
        match parsed_cancel.action {
            CliAction::Command {
                command_name, args, ..
            } => {
                assert_eq!(command_name, "schedule_cancel");
                assert_eq!(args["timer_id"], json!("tmr-99"));
                assert_eq!(args["reason"], json!("任务已完成"));
            }
            other => panic!("unexpected action: {other:?}"),
        }
        assert_eq!(
            parse_args(&to_args(&["schedule", "cancel"]))
                .unwrap_err()
                .exit_code,
            EXIT_USAGE
        );

        // 6. Help specs, managed skill, and 3-engine prompts all advertise `schedule wake`
        //    and respect strict byte budgets.
        let top = usage_text();
        assert!(top.contains("schedule wake"));
        assert!(top.contains("schedule cancel"));
        assert!(
            workbench_core::context::MANAGED_DELEGATION_SKILL_MD
                .contains("p4d-cli schedule wake")
        );
        assert!(
            workbench_core::context::STATIC_SOFTWARE_PREFIX.len()
                <= workbench_core::context::MAX_STATIC_SOFTWARE_BYTES
        );
        assert!(
            workbench_core::context::STATIC_SOFTWARE_PREFIX.contains("p4d-cli schedule wake")
        );
        assert!(
            workbench_core::context::AGY_FIRST_TURN_BOOTSTRAP_WITH_SKILL.len()
                <= workbench_core::context::MAX_AGY_BOOTSTRAP_BYTES
        );
        assert!(
            workbench_core::context::AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL.len()
                <= workbench_core::context::MAX_AGY_BOOTSTRAP_BYTES
        );
        assert!(
            workbench_core::context::AGY_FIRST_TURN_BOOTSTRAP_WITH_SKILL
                .contains("p4d-cli schedule wake")
        );
        assert!(
            workbench_core::harness::workbench_cli_system_instructions().contains("schedule wake")
        );
    }
}
