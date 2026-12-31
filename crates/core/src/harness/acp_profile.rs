//! Orca-aligned ACP Harness Profiles & Dialect normalizers (`WO-204`).
//!
//! Mirrors stablyai/orca's `acp-launch-registry.ts` + `acp-dialects/opencode-dialect.ts`:
//! one shared ACP JSON-RPC 2.0 stdio client ([`crate::harness::agy::AgyClient`]) parameterized
//! by per-harness [`AcpHarnessProfile`] launch specs and dialect flags.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::harness::agy::AGY_CLI_DISABLE_AUTO_UPDATE_ENV;
use crate::harness::{HarnessError, apply_sanitized_harness_env};
use crate::model::{HarnessKind, ModelOption};
use crate::process::ManagedProcessTree;

/// CLI arguments used to list OpenCode models as a fallback (Orca `OPENCODE_MODEL_LISTING_ARGS`).
pub const OPENCODE_MODEL_LISTING_ARGS: &[&str] = &["models"];

/// Default timeout for `opencode models` CLI catalog listing.
pub const DEFAULT_OPENCODE_MODELS_CLI_TIMEOUT: Duration = Duration::from_secs(15);

/// Per-harness ACP launch specification and protocol dialect profile (Orca-aligned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpHarnessProfile {
    pub kind: HarnessKind,
    pub acp_args: &'static [&'static str],
    pub extra_env: &'static [(&'static str, &'static str)],
    pub supports_agy_background_observer: bool,
    pub supports_agy_gemini_rules: bool,
    pub supports_agy_quota_banner: bool,
    pub diff_null_old_text_is_new_file: bool,
    pub normalize_opencode_raw_output: bool,
    pub default_interaction_mode: Option<&'static str>,
}

/// Static ACP profile for native Antigravity (`agy acp --stdio`).
pub static AGY_ACP_PROFILE: AcpHarnessProfile = AcpHarnessProfile {
    kind: HarnessKind::Agy,
    acp_args: &["acp", "--stdio"],
    extra_env: &[(AGY_CLI_DISABLE_AUTO_UPDATE_ENV, "true")],
    supports_agy_background_observer: true,
    supports_agy_gemini_rules: true,
    supports_agy_quota_banner: true,
    diff_null_old_text_is_new_file: true,
    normalize_opencode_raw_output: false,
    default_interaction_mode: Some("default"),
};

/// Static ACP profile for OpenCode (`opencode acp`, aligned with Orca `opencode-dialect.ts`).
pub static OPENCODE_ACP_PROFILE: AcpHarnessProfile = AcpHarnessProfile {
    kind: HarnessKind::OpenCode,
    acp_args: &["acp"],
    extra_env: &[
        ("OPENCODE_CLIENT", "acp"),
        ("OPENCODE_ENABLE_QUESTION_TOOL", "false"),
    ],
    supports_agy_background_observer: false,
    supports_agy_gemini_rules: false,
    supports_agy_quota_banner: false,
    diff_null_old_text_is_new_file: true,
    normalize_opencode_raw_output: true,
    default_interaction_mode: Some("build"),
};

/// Static ACP profile for Qwen Code (`qwen --acp`, aligned with Orca `acp-launch-registry.ts`, `WO-205`).
pub static QWEN_CODE_ACP_PROFILE: AcpHarnessProfile = AcpHarnessProfile {
    kind: HarnessKind::QwenCode,
    acp_args: &["--acp"],
    extra_env: &[],
    supports_agy_background_observer: false,
    supports_agy_gemini_rules: false,
    supports_agy_quota_banner: false,
    diff_null_old_text_is_new_file: true,
    normalize_opencode_raw_output: false,
    default_interaction_mode: Some("default"),
};

/// Static ACP profile for Kilo (`kilo acp`, OpenCode-dialect compatible, `WO-205`).
pub static KILO_ACP_PROFILE: AcpHarnessProfile = AcpHarnessProfile {
    kind: HarnessKind::Kilo,
    acp_args: &["acp"],
    extra_env: &[("KILO_ENABLE_QUESTION_TOOL", "false")],
    supports_agy_background_observer: false,
    supports_agy_gemini_rules: false,
    supports_agy_quota_banner: false,
    diff_null_old_text_is_new_file: true,
    normalize_opencode_raw_output: true,
    default_interaction_mode: Some("code"),
};

/// Static ACP profile for OMP (`omp acp`, `PI_NO_PTY=1`, `WO-205`).
pub static OMP_ACP_PROFILE: AcpHarnessProfile = AcpHarnessProfile {
    kind: HarnessKind::Omp,
    acp_args: &["acp"],
    extra_env: &[("PI_NO_PTY", "1")],
    supports_agy_background_observer: false,
    supports_agy_gemini_rules: false,
    supports_agy_quota_banner: false,
    diff_null_old_text_is_new_file: true,
    normalize_opencode_raw_output: false,
    default_interaction_mode: Some("default"),
};

/// Static ACP profile for Cline (`cline --acp`, `CLINE_SESSION_BACKEND_MODE=local`, `WO-205`).
pub static CLINE_ACP_PROFILE: AcpHarnessProfile = AcpHarnessProfile {
    kind: HarnessKind::Cline,
    acp_args: &["--acp"],
    extra_env: &[("CLINE_SESSION_BACKEND_MODE", "local")],
    supports_agy_background_observer: false,
    supports_agy_gemini_rules: false,
    supports_agy_quota_banner: false,
    diff_null_old_text_is_new_file: true,
    normalize_opencode_raw_output: false,
    default_interaction_mode: Some("act"),
};

impl AcpHarnessProfile {
    /// Returns the static [`AcpHarnessProfile`] for an ACP-backed [`HarnessKind`].
    pub const fn for_harness(kind: HarnessKind) -> Option<&'static Self> {
        match kind {
            HarnessKind::Agy => Some(&AGY_ACP_PROFILE),
            HarnessKind::OpenCode => Some(&OPENCODE_ACP_PROFILE),
            HarnessKind::QwenCode => Some(&QWEN_CODE_ACP_PROFILE),
            HarnessKind::Kilo => Some(&KILO_ACP_PROFILE),
            HarnessKind::Omp => Some(&OMP_ACP_PROFILE),
            HarnessKind::Cline => Some(&CLINE_ACP_PROFILE),
            HarnessKind::Codex | HarnessKind::Pi => None,
        }
    }
}

/// Normalizes OpenCode ACP `tool_call` / `tool_call_update` `rawOutput` payloads in place,
/// matching Orca `src/main/acp/acp-dialects/opencode-dialect.ts` `normalizeToolUpdate`:
///
/// - When `stdout` is absent or `null`, populates `stdout` from `rawOutput.output` or
///   `rawOutput.metadata.output` (string) without clobbering an existing `stdout`.
/// - When neither `exitCode` nor `exit_code` is present as a non-null value, populates
///   `exitCode` from `rawOutput.metadata.exit` (numeric) without clobbering existing fields.
pub fn normalize_opencode_tool_raw_output(raw_output: &mut Value) {
    let Some(obj) = raw_output.as_object_mut() else {
        return;
    };

    let has_stdout = obj.get("stdout").is_some_and(|v| !v.is_null());
    if !has_stdout {
        let fallback_output = obj
            .get("output")
            .and_then(Value::as_str)
            .or_else(|| {
                obj.get("metadata")
                    .and_then(Value::as_object)
                    .and_then(|meta| meta.get("output"))
                    .and_then(Value::as_str)
            })
            .map(str::to_string);
        if let Some(output) = fallback_output {
            obj.insert("stdout".to_string(), Value::String(output));
        }
    }

    let has_exit_code = obj.get("exitCode").is_some_and(|v| !v.is_null())
        || obj.get("exit_code").is_some_and(|v| !v.is_null());
    if !has_exit_code {
        let fallback_exit = obj
            .get("metadata")
            .and_then(Value::as_object)
            .and_then(|meta| meta.get("exit"))
            .and_then(Value::as_i64);
        if let Some(code) = fallback_exit {
            obj.insert("exitCode".to_string(), Value::from(code));
        }
    }
}

/// Parses `opencode models` stdout lines (`provider/model`, one per line) into deduplicated
/// [`ModelOption`] entries tagged with [`HarnessKind::OpenCode`].
pub fn parse_opencode_models_cli_output(stdout: &str) -> Vec<ModelOption> {
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.chars().any(char::is_whitespace)
            || !line.contains('/')
        {
            continue;
        }
        let Some((provider, model_part)) = line.split_once('/') else {
            continue;
        };
        if provider.trim().is_empty() || model_part.trim().is_empty() {
            continue;
        }
        if !seen.insert(line.to_string()) {
            continue;
        }
        models.push(ModelOption {
            id: line.to_string(),
            label: line.to_string(),
            harness: HarnessKind::OpenCode,
            context_window_tokens: None,
            supports_image: None,
            supported_thinking_levels: Vec::new(),
        });
    }
    models
}

/// Executes `opencode models` via a Job-Object-managed subprocess (cleanly supporting Windows
/// `.cmd`/`.bat` shims with `CREATE_NO_WINDOW`) and parses the returned `provider/model` list.
pub fn list_opencode_models_via_cli(
    binary_path: &Path,
    cwd: Option<&Path>,
    extra_env: &[(String, String)],
    timeout: Duration,
) -> Result<Vec<ModelOption>, HarnessError> {
    let mut cmd = {
        #[cfg(windows)]
        {
            let is_batch_shim = binary_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
                });
            if is_batch_shim {
                let mut cmd = Command::new("cmd.exe");
                cmd.arg("/d")
                    .arg("/v:off")
                    .arg("/c")
                    .arg(binary_path)
                    .args(OPENCODE_MODEL_LISTING_ARGS);
                cmd
            } else {
                let mut cmd = Command::new(binary_path);
                cmd.args(OPENCODE_MODEL_LISTING_ARGS);
                cmd
            }
        }
        #[cfg(not(windows))]
        {
            let mut cmd = Command::new(binary_path);
            cmd.args(OPENCODE_MODEL_LISTING_ARGS);
            cmd
        }
    };
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    apply_sanitized_harness_env(&mut cmd, extra_env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut tree = ManagedProcessTree::spawn(&mut cmd)
        .map_err(|err| HarnessError::new(format!("执行 opencode models 失败：{err}")))?;
    let (_, stdout, stderr) = tree.take_stdio();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match tree.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = tree.terminate_and_wait(Duration::from_secs(2));
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = tree.terminate_and_wait(Duration::from_secs(2));
                break None;
            }
        }
    };
    let _ = tree.terminate_and_wait(Duration::from_secs(2));

    let stdout_bytes = stdout_handle.join().unwrap_or_default();
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    let Some(exit_status) = status else {
        return Err(HarnessError::new(format!(
            "opencode models 执行超时（{}ms）",
            timeout.as_millis()
        )));
    };
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let parsed = parse_opencode_models_cli_output(&stdout_text);
    if !exit_status.success() && parsed.is_empty() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        return Err(HarnessError::new(format!(
            "opencode models 退出异常（{exit_status}）：{}",
            stderr_text.trim()
        )));
    }
    Ok(parsed)
}
