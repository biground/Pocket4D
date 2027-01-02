//! agy (`agy acp --stdio`) Agent Client Protocol (ACP) JSON-RPC 2.0 stdio client,
//! `session/update` projector, and bidirectional `session/request_permission` +
//! `elicitation/create` interaction bridge (`M3-01` & `M3-02`).
//!
//! Aligned with `agy-background-wake/packages/adapters/antigravity/src/{acp-transport.ts,acp-types.ts,acp-projection.ts}`
//! and `.workorders/001/TECH_BASELINES.md` §4.3:
//! - Spawns `agy acp --stdio` inside a Windows Job Object ([`ManagedProcessTree`])
//! - Runs independent reader, writer, and stderr-drain threads connected by bounded `flume`
//!   channels with anti-deadlock shutdown
//! - Supports ACP Client -> Server methods: `initialize`, `session/new`, `session/load`,
//!   `session/prompt` (non-blocking async dispatch supporting concurrent in-flight steering),
//!   `session/cancel` (JSON-RPC notification), `session/set_mode`, and `session/set_config_option`
//! - Projects all ACP `session/update` notifications: `agent_message_chunk` (`agent.text`),
//!   `agent_thought_chunk` (`agent.thought`), `tool_call` (`tool.call`), `tool_call_update`
//!   (`tool.update`), `usage_update` (`usage.context`), `config_option_update` (`config.update`),
//!   `current_mode_update` (`mode.update`), and `session_info_update` (`session.info`)
//! - Bridges ACP Server -> Client bidirectional requests (`session/request_permission` and
//!   `elicitation/create`) with locally unique keys & atomic single-consume replies, while
//!   immediately answering unknown bidirectional requests with JSON-RPC `-32601`.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flume::{Receiver, Sender};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::harness::acp_profile::{
    AGY_ACP_PROFILE, AcpHarnessProfile, normalize_opencode_tool_raw_output,
};
use crate::harness::{
    HarnessError, JSONRPC_METHOD_NOT_FOUND, ServerRequestResponse, agy_thought_level_str,
    apply_sanitized_harness_env, thinking_level_from_agy,
};
use crate::model::{
    AgyModeOption, AgyPlanEntry, AgyPlanStepStatus, AgySlashCommand, ApprovalDetail,
    ApprovalTargetKind, HarnessKind, InteractionCard, InteractionPayload, InteractionResolution,
    ModelOption, PendingInteractionKind, PendingInteractionRef, QuestionDetail, QuestionOption,
    QuestionPromptItem, ThinkingLevel, ToolCallRecord, ToolPayload, ToolStatus, UnifiedDiffFile,
    normalize_agy_slash_commands,
};
use crate::process::{
    JobError, ManagedProcessTree, ProcessJob, discover_acp_binary_for_harness, discover_agy_binary,
    discover_opencode_binary,
};
use crate::theme::ToolCategory;

/// ACP protocol version negotiated during `initialize`.
pub const AGY_ACP_PROTOCOL_VERSION: u64 = 1;
/// Bounded outbound JSON-RPC line queue capacity.
pub const DEFAULT_WRITER_QUEUE_CAPACITY: usize = 256;
/// Bounded inbound projected event queue capacity.
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 1024;
/// Default RPC timeout for control requests (`initialize`, `session/new`, `session/load`, etc.).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Environment variable disabling agy's background auto-updater (`A-03` / P1-6).
/// Prevents Windows background updater focus-stealing and mid-probe binary replacement.
pub const AGY_CLI_DISABLE_AUTO_UPDATE_ENV: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";
/// Optional environment variable overriding the Gemini-family rules directory
/// (defaults to `<HOME>/.p4d-rules/gemini`) for `agy` ACP `additionalDirectories`
/// and `agy --print --add-dir` isolation (`WO-175`).
pub const P4D_AGY_GEMINI_RULES_DIR_ENV: &str = "P4D_AGY_GEMINI_RULES_DIR";

/// Serializes unit tests that mutate [`P4D_AGY_GEMINI_RULES_DIR_ENV`] across the crate.
#[cfg(test)]
pub(crate) static AGY_RULES_ENV_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Model family classification for `agy` per-family rules directory isolation (`WO-175`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgyModelFamily {
    Gemini,
    Claude,
    Other,
}

impl AgyModelFamily {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::Claude => "claude",
            Self::Other => "other",
        }
    }
}

/// Classifies an optional `agy` model identifier into its model family (`WO-175`).
///
/// - Contains `"gemini"` (ASCII case-insensitive) -> [`AgyModelFamily::Gemini`]
/// - Contains `"claude"` (ASCII case-insensitive) -> [`AgyModelFamily::Claude`]
/// - Empty, `None`, or any other model -> [`AgyModelFamily::Other`]
pub fn agy_model_family_for_model(model_id: Option<&str>) -> AgyModelFamily {
    let Some(trimmed) = model_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return AgyModelFamily::Other;
    };
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("gemini") {
        AgyModelFamily::Gemini
    } else if lower.contains("claude") {
        AgyModelFamily::Claude
    } else {
        AgyModelFamily::Other
    }
}

/// Returns `true` when switching an existing `agy` session from `current_model` to `next_model`
/// crosses a model-family boundary (e.g. `Gemini <-> Claude` or `Gemini <-> Other`), requiring a
/// clean native `agy` session reset so historical rules do not leak (`WO-175`).
///
/// Same-family switches (e.g. `gemini-4-neon <-> gemini-4-carbon`, `claude-sonnet <-> claude-opus`)
/// and unset/blank `next_model` return `false` so the native session can be reused.
pub fn agy_model_switch_crosses_family(
    current_model: Option<&str>,
    next_model: Option<&str>,
) -> bool {
    let Some(next) = next_model.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    agy_model_family_for_model(current_model) != agy_model_family_for_model(Some(next))
}

fn resolve_agy_gemini_rules_dir_override_from_env() -> Option<PathBuf> {
    let raw = std::env::var_os(P4D_AGY_GEMINI_RULES_DIR_ENV)?;
    if let Some(s) = raw.to_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    } else if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn resolve_agy_rules_home_dir() -> Option<PathBuf> {
    crate::model::resolve_user_home_dir().or_else(std::env::home_dir)
}

/// Pure rules-directory resolver with explicit override and home-directory inputs (`WO-175`).
///
/// Only [`AgyModelFamily::Gemini`] returns the rules directory (`gemini_rules_dir_override` if
/// provided and non-empty, otherwise `<home_dir>/.p4d-rules/gemini`), and ONLY when that path
/// exists on disk and is a directory (`Path::is_dir`). Claude, other, empty, and `None` models
/// always return an empty `Vec`.
pub fn resolve_agy_additional_dirs_for_model_with_paths(
    model_id: Option<&str>,
    gemini_rules_dir_override: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<String> {
    if agy_model_family_for_model(model_id) != AgyModelFamily::Gemini {
        return Vec::new();
    }
    let explicit_override = gemini_rules_dir_override.and_then(|p| {
        if let Some(s) = p.to_str() {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        } else {
            (!p.as_os_str().is_empty()).then(|| p.to_path_buf())
        }
    });
    let candidate = explicit_override.or_else(|| {
        home_dir
            .filter(|p| !p.as_os_str().is_empty())
            .map(|home| home.join(".p4d-rules").join("gemini"))
    });
    match candidate {
        Some(dir) if dir.is_dir() => vec![dir.to_string_lossy().into_owned()],
        _ => Vec::new(),
    }
}

/// Resolves native `additionalDirectories` / `--add-dir` paths for `model_id` (`WO-175`).
///
/// - Gemini family: checks `P4D_AGY_GEMINI_RULES_DIR` if set and non-empty, else
///   `<HOME>/.p4d-rules/gemini`, returning the directory only when it exists and is a directory.
/// - Claude / Other / empty / `None`: always returns an empty list.
pub fn resolve_agy_additional_dirs_for_model(model_id: Option<&str>) -> Vec<String> {
    let override_dir = resolve_agy_gemini_rules_dir_override_from_env();
    let home_dir = if override_dir.is_none() {
        resolve_agy_rules_home_dir()
    } else {
        None
    };
    resolve_agy_additional_dirs_for_model_with_paths(
        model_id,
        override_dir.as_deref(),
        home_dir.as_deref(),
    )
}

/// Platform-aware probe timeout for agy ACP startup/readiness checks (`A-03` / P1-6).
/// Windows keeps >= 15s to tolerate slow `agy.exe` cold start and session listing.
pub const fn agy_probe_timeout_for_platform(is_windows: bool) -> Duration {
    if is_windows {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    }
}

/// Default agy ACP probe timeout on the current platform (`15s` on Windows, `5s` on Unix).
pub const DEFAULT_PROBE_TIMEOUT: Duration = agy_probe_timeout_for_platform(cfg!(windows));

/// Default timeout for ACP `initialize` handshake (at least [`DEFAULT_PROBE_TIMEOUT`] and >= 15s on Windows).
pub const DEFAULT_INITIALIZE_TIMEOUT: Duration = DEFAULT_RPC_TIMEOUT;
/// Number of recent stderr lines retained for diagnostics without risking pipe deadlock.
const MAX_STDERR_LINES: usize = 32;

/// Process-wide monotonic sequence guaranteeing locally unique server-request tracking keys
/// even when the peer reuses JSON-RPC IDs (`1`, `2`, ...) across sessions or restarts (`R-012`).
static AGY_SERVER_REQ_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_agy_server_request_key() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let seq = AGY_SERVER_REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("agy-sreq-{ms:x}-{seq}")
}

/// Launch specification for an ACP JSON-RPC 2.0 stdio subprocess (`agy acp --stdio`,
/// `opencode acp`, or a test fixture).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyLaunchConfig {
    pub harness: HarnessKind,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl AgyLaunchConfig {
    /// Builds an Orca-aligned ACP launch configuration for `kind` using its static
    /// [`AcpHarnessProfile`] (`acp_args` and `extra_env`).
    pub fn for_harness(kind: HarnessKind, binary_path: PathBuf) -> Self {
        let profile = AcpHarnessProfile::for_harness(kind).unwrap_or(&AGY_ACP_PROFILE);
        Self {
            harness: profile.kind,
            program: binary_path,
            args: profile.acp_args.iter().map(|s| (*s).to_string()).collect(),
            cwd: None,
            env: profile
                .extra_env
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        }
    }

    /// Builds the standard `agy acp --stdio` launch configuration for `binary_path`
    /// (without `--dangerously-skip-permissions`; opt in explicitly via [`Self::with_skip_permissions`]).
    /// Always injects `AGY_CLI_DISABLE_AUTO_UPDATE=true` to prevent background updater interference.
    pub fn for_binary(binary_path: PathBuf) -> Self {
        Self::for_harness(HarnessKind::Agy, binary_path)
    }

    /// Discovers the local binary for any ACP-backed `kind` (`Agy`, `OpenCode`, `QwenCode`,
    /// `Kilo`, `Omp`, `Cline`) and builds its launch config from [`AcpHarnessProfile::for_harness`].
    pub fn discover_for_harness(
        kind: HarnessKind,
        override_path: Option<&Path>,
    ) -> Result<Self, HarnessError> {
        match kind {
            HarnessKind::Agy => {
                let path = discover_agy_binary(override_path).ok_or_else(|| {
                    HarnessError::new(
                        "未在本机找到 agy.EXE（请通过 --agy-path 或 WORKBENCH_AGY_PATH 指定路径）",
                    )
                })?;
                Ok(Self::for_harness(HarnessKind::Agy, path))
            }
            HarnessKind::OpenCode => {
                let path = discover_opencode_binary(override_path).ok_or_else(|| {
                    HarnessError::new(
                        "未在本机找到 opencode 可执行文件（请通过 --opencode-path 或 WORKBENCH_OPENCODE_PATH 指定路径）",
                    )
                })?;
                Ok(Self::for_harness(HarnessKind::OpenCode, path))
            }
            HarnessKind::QwenCode | HarnessKind::Kilo | HarnessKind::Omp | HarnessKind::Cline => {
                let (cli_flag, env_var) = match kind {
                    HarnessKind::QwenCode => ("--qwen-path", "WORKBENCH_QWEN_PATH"),
                    HarnessKind::Kilo => ("--kilo-path", "WORKBENCH_KILO_PATH"),
                    HarnessKind::Omp => ("--omp-path", "WORKBENCH_OMP_PATH"),
                    HarnessKind::Cline => ("--cline-path", "WORKBENCH_CLINE_PATH"),
                    _ => unreachable!(),
                };
                let path = discover_acp_binary_for_harness(kind, override_path).ok_or_else(|| {
                    HarnessError::new(format!(
                        "未在本机找到 {} 可执行文件（请通过 {cli_flag} 或 {env_var} 指定路径）",
                        kind.code()
                    ))
                })?;
                Ok(Self::for_harness(kind, path))
            }
            other => Err(HarnessError::new(format!(
                "{} 不是 ACP 协议引擎，无法构造 ACP 启动配置",
                other.label()
            ))),
        }
    }

    /// Discovers the local `agy` binary via M3-01 precedence and builds its launch config.
    pub fn discover(override_path: Option<&Path>) -> Result<Self, HarnessError> {
        Self::discover_for_harness(HarnessKind::Agy, override_path)
    }

    /// Sets the working directory for the spawned `agy acp --stdio` process.
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Returns `true` when `--dangerously-skip-permissions` is present in `self.args`.
    pub fn has_skip_permissions(&self) -> bool {
        self.args
            .iter()
            .any(|a| a == "--dangerously-skip-permissions")
    }

    /// Appends or removes `--dangerously-skip-permissions` as requested.
    pub fn with_skip_permissions(mut self, skip: bool) -> Self {
        if skip {
            if !self
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
            {
                self.args.push("--dangerously-skip-permissions".to_string());
            }
        } else {
            self.args
                .retain(|a| a != "--dangerously-skip-permissions");
        }
        self
    }

    /// Inserts or replaces an environment variable passed to the spawned `agy acp --stdio` process.
    ///
    /// On Windows, deduplicates ASCII case-variant keys and ignores alternate-case spellings of
    /// `AGY_CLI_DISABLE_AUTO_UPDATE` so they cannot shadow the canonical uppercase entry.
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        let value = value.into();
        #[cfg(windows)]
        {
            if key.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
                && key != AGY_CLI_DISABLE_AUTO_UPDATE_ENV
            {
                return self;
            }
            self.env.retain(|(k, _)| !k.eq_ignore_ascii_case(&key));
            self.env.push((key, value));
        }
        #[cfg(not(windows))]
        {
            if let Some((_, existing)) = self.env.iter_mut().find(|(k, _)| *k == key) {
                *existing = value;
            } else {
                self.env.push((key, value));
            }
        }
        self
    }

    /// Merges multiple environment variables into this agy launch configuration.
    pub fn with_env_vars(mut self, vars: &[(String, String)]) -> Self {
        for (k, v) in vars {
            self = self.with_env(k.clone(), v.clone());
        }
        self
    }
}

/// Parsed response from ACP `initialize`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyInitializeResult {
    pub protocol_version: u64,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub supports_load_session: bool,
    pub supports_resume_session: bool,
    /// Explicitly reported ACP `agentCapabilities.sessionCapabilities.fork` / `forkSession` capability (`V3-19`).
    /// `None` when not advertised (client attempts `session/fork` and degrades gracefully on method-not-found).
    pub supports_fork_session: Option<bool>,
    /// Explicitly reported ACP `agentCapabilities.promptCapabilities.image` flag (`V3-14`).
    pub supports_image_prompt: Option<bool>,
    pub raw: Value,
}

/// Returns `true` when an ACP `session/fork` error indicates the running `agy` binary does not
/// implement `session/fork` or cannot natively fork the target session (`V3-19`).
pub fn is_agy_fork_unsupported_error(err: &HarnessError) -> bool {
    if err.rpc_code == Some(JSONRPC_METHOD_NOT_FOUND) {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("method not found")
        || lower.contains("unknown method")
        || lower.contains("not supported")
        || lower.contains("unsupported")
        || lower.contains("not implemented")
        || lower.contains("session not found")
        || lower.contains("not found")
}

/// One selectable choice inside an ACP [`AgyConfigOption`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyConfigOptionChoice {
    pub value: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub supports_image: Option<bool>,
}

/// One session configuration option advertised by `session/new`, `session/load`,
/// `session/set_config_option`, or `config_option_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyConfigOption {
    pub id: String,
    pub name: String,
    pub category: Option<String>,
    pub option_type: Option<String>,
    pub current_value: String,
    pub options: Vec<AgyConfigOptionChoice>,
}

/// One mode entry inside ACP `modes.availableModes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyModeEntry {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

impl AgyModeEntry {
    pub fn to_mode_option(&self) -> AgyModeOption {
        AgyModeOption {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
        }
    }
}

/// ACP session mode state (`currentModeId` + `availableModes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyModesState {
    pub current_mode_id: Option<String>,
    pub available_modes: Vec<AgyModeEntry>,
}

/// Model entry inside ACP `models.availableModels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyAvailableModel {
    pub model_id: String,
    pub name: String,
    #[serde(default)]
    pub supports_image: Option<bool>,
}

/// Base64-encoded image content block sent in ACP `session/prompt` (`V3-14`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyImageBlock {
    pub mime_type: String,
    pub data_base64: String,
}

/// Builds the ACP `session/prompt` `prompt` array combining optional text and `image` blocks.
pub fn build_agy_prompt_blocks(
    text: &str,
    images: &[AgyImageBlock],
) -> Result<Vec<Value>, HarnessError> {
    let mut blocks = Vec::new();
    if !text.trim().is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": text,
        }));
    }
    for img in images {
        let mime = img.mime_type.trim();
        if mime.is_empty() || img.data_base64.is_empty() {
            return Err(HarnessError::new("agy ACP 图像块缺少 mimeType 或 base64 数据"));
        }
        blocks.push(json!({
            "type": "image",
            "data": img.data_base64,
            "mimeType": mime,
        }));
    }
    if blocks.is_empty() {
        return Err(HarnessError::new("agy prompt 不能为空（既无正文也无图片附件）"));
    }
    Ok(blocks)
}

/// Result returned by ACP `session/new` or `session/load`.
#[derive(Debug, Clone, PartialEq)]
pub struct AgySessionOpenResult {
    pub session_id: String,
    pub current_model_id: Option<String>,
    pub available_models: Vec<AgyAvailableModel>,
    pub modes: Option<AgyModesState>,
    pub config_options: Vec<AgyConfigOption>,
    /// Non-replay control/metadata/interaction events concurrently consumed strictly before the
    /// formal `session/load` JSON-RPC response arrived, in exact FIFO order (`P1-R15-01`).
    pub retained_events: Vec<AgyEvent>,
    pub raw: Value,
}

impl AgySessionOpenResult {
    /// Projects ACP `configOptions` and `models.availableModels` into workbench
    /// `(models, thinking_levels, effective_model_id, effective_thinking_level)`.
    pub fn project_catalog(
        &self,
    ) -> (
        Vec<ModelOption>,
        Vec<ThinkingLevel>,
        Option<String>,
        Option<ThinkingLevel>,
    ) {
        self.project_catalog_for_harness(HarnessKind::Agy)
    }

    /// Projects ACP `configOptions` and `models.availableModels` tagged with `harness`.
    pub fn project_catalog_for_harness(
        &self,
        harness: HarnessKind,
    ) -> (
        Vec<ModelOption>,
        Vec<ThinkingLevel>,
        Option<String>,
        Option<ThinkingLevel>,
    ) {
        project_acp_config_options(
            harness,
            &self.config_options,
            &self.available_models,
            self.current_model_id.as_deref(),
        )
    }
}

/// Projects ACP `configOptions` (and optional fallback `availableModels`) into workbench
/// model options, thinking levels, and active effective selections for `HarnessKind::Agy`.
pub fn project_agy_config_options(
    config_options: &[AgyConfigOption],
    available_models: &[AgyAvailableModel],
    fallback_current_model: Option<&str>,
) -> (
    Vec<ModelOption>,
    Vec<ThinkingLevel>,
    Option<String>,
    Option<ThinkingLevel>,
) {
    project_acp_config_options(
        HarnessKind::Agy,
        config_options,
        available_models,
        fallback_current_model,
    )
}

/// Projects ACP `configOptions` (and optional fallback `availableModels`) into workbench
/// model options, thinking levels, and active effective selections for any ACP `harness`.
pub fn project_acp_config_options(
    harness: HarnessKind,
    config_options: &[AgyConfigOption],
    available_models: &[AgyAvailableModel],
    fallback_current_model: Option<&str>,
) -> (
    Vec<ModelOption>,
    Vec<ThinkingLevel>,
    Option<String>,
    Option<ThinkingLevel>,
) {
    let model_opt = config_options
        .iter()
        .find(|opt| opt.category.as_deref() == Some("model") || opt.id == "model");
    let thought_opt = config_options
        .iter()
        .find(|opt| opt.id == "thought_level" || opt.category.as_deref() == Some("thought_level"));

    let mut models = Vec::new();
    if let Some(opt) = model_opt {
        for choice in &opt.options {
            let label = if choice.name.trim().is_empty() {
                choice.value.clone()
            } else {
                choice.name.clone()
            };
            models.push(ModelOption {
                id: choice.value.clone(),
                label,
                harness,
                context_window_tokens: None,
                supports_image: choice.supports_image,
                supported_thinking_levels: Vec::new(),
            });
        }
    }
    if models.is_empty() {
        for avail in available_models {
            let label = if avail.name.trim().is_empty() {
                avail.model_id.clone()
            } else {
                avail.name.clone()
            };
            models.push(ModelOption {
                id: avail.model_id.clone(),
                label,
                harness,
                context_window_tokens: None,
                supports_image: avail.supports_image,
                supported_thinking_levels: Vec::new(),
            });
        }
    }

    let current_model = model_opt
        .map(|opt| opt.current_value.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            fallback_current_model
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let mut levels = Vec::new();
    if let Some(opt) = thought_opt {
        for choice in &opt.options {
            if let Some(lvl) = thinking_level_from_agy(&choice.value)
                && !levels.contains(&lvl)
            {
                levels.push(lvl);
            }
        }
    }
    let current_thinking = thought_opt.and_then(|opt| thinking_level_from_agy(&opt.current_value));

    // ACP lists base IDs in the model selector, but encodes each model's
    // efforts in availableModels (e.g. gemini-4-neon-xhigh). The live
    // thought_level selector only describes the current model.
    if model_opt.is_some() {
        for model in &mut models {
            if current_model.as_deref() == Some(&model.id) && !levels.is_empty() {
                model.supported_thinking_levels = levels.clone();
                continue;
            }
            let variants: Vec<_> = available_models
                .iter()
                .filter_map(|entry| entry.model_id.rsplit_once('-'))
                .filter(|(base, _)| *base == model.id)
                .filter_map(|(_, suffix)| thinking_level_from_agy(suffix))
                .collect();
            model.supported_thinking_levels = ThinkingLevel::ALL
                .iter()
                .copied()
                .filter(|level| variants.contains(level))
                .collect();
        }
    }

    (models, levels, current_model, current_thinking)
}

/// Resolves a workbench model ID against live ACP `configOptions`, returning `(config_id, value)`.
pub fn resolve_agy_model_config_target(
    config_options: &[AgyConfigOption],
    requested_model_id: &str,
) -> Option<(String, String)> {
    let trimmed = requested_model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(opt) = config_options
        .iter()
        .find(|o| o.category.as_deref() == Some("model") || o.id == "model")
    {
        if let Some(exact) = opt.options.iter().find(|c| c.value == trimmed) {
            return Some((opt.id.clone(), exact.value.clone()));
        }
        if let Some(by_name) = opt
            .options
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(trimmed))
        {
            return Some((opt.id.clone(), by_name.value.clone()));
        }
        if opt.options.is_empty() {
            return Some((opt.id.clone(), trimmed.to_string()));
        }
        return None;
    }
    if config_options.is_empty() {
        Some(("model".to_string(), trimmed.to_string()))
    } else {
        None
    }
}

/// Resolves a workbench [`ThinkingLevel`] against live ACP `thought_level` `configOptions`,
/// returning `(config_id, wire_value)`.
pub fn resolve_agy_thought_level_target(
    config_options: &[AgyConfigOption],
    level: ThinkingLevel,
) -> Option<(String, String)> {
    let desired = agy_thought_level_str(level);
    if let Some(opt) = config_options
        .iter()
        .find(|o| o.id == "thought_level" || o.category.as_deref() == Some("thought_level"))
    {
        if let Some(exact) = opt
            .options
            .iter()
            .find(|c| c.value.eq_ignore_ascii_case(desired))
        {
            return Some((opt.id.clone(), exact.value.clone()));
        }
        if let Some(mapped) = opt
            .options
            .iter()
            .find(|c| thinking_level_from_agy(&c.value) == Some(level))
        {
            return Some((opt.id.clone(), mapped.value.clone()));
        }
        // Older workbench versions persisted agy's xhigh as Max.
        if level == ThinkingLevel::Max
            && let Some(legacy) = opt
                .options
                .iter()
                .find(|c| thinking_level_from_agy(&c.value) == Some(ThinkingLevel::XHigh))
        {
            return Some((opt.id.clone(), legacy.value.clone()));
        }
        if opt.options.is_empty() {
            return Some((opt.id.clone(), desired.to_string()));
        }
        return None;
    }
    if config_options.is_empty() {
        Some(("thought_level".to_string(), desired.to_string()))
    } else {
        None
    }
}

/// Token usage optionally returned on ACP `PromptResponse`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgyPromptUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
}

/// Parsed ACP `tool_call` or `tool_call_update` payload.
#[derive(Debug, Clone, PartialEq)]
pub struct AgyToolCallUpdate {
    pub tool_call_id: String,
    pub name: Option<String>,
    pub title: Option<String>,
    pub kind: Option<String>,
    pub status: Option<String>,
    pub args: Option<Value>,
    pub raw_output: Option<Value>,
    pub content: Vec<Value>,
    pub locations: Vec<String>,
}

impl AgyToolCallUpdate {
    /// Merges non-empty fields from an incremental `tool_call_update` into this state.
    pub fn merge_from(&mut self, incoming: AgyToolCallUpdate) {
        if let Some(name) = incoming.name.filter(|s| !s.trim().is_empty()) {
            self.name = Some(name);
        }
        if let Some(title) = incoming.title.filter(|s| !s.trim().is_empty()) {
            self.title = Some(title);
        }
        if let Some(kind) = incoming.kind.filter(|s| !s.trim().is_empty()) {
            self.kind = Some(kind);
        }
        if let Some(status) = incoming.status.filter(|s| !s.trim().is_empty()) {
            self.status = Some(status);
        }
        if let Some(args) = incoming.args {
            self.args = Some(args);
        }
        if let Some(raw_output) = incoming.raw_output {
            self.raw_output = Some(raw_output);
        }
        if !incoming.content.is_empty() {
            self.content = incoming.content;
        }
        if !incoming.locations.is_empty() {
            self.locations = incoming.locations;
        }
    }

    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.title.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("tool")
    }

    pub fn tool_status(&self) -> ToolStatus {
        match self.status.as_deref().map(str::trim) {
            Some("completed") => ToolStatus::Succeeded,
            Some("failed") | Some("error") => ToolStatus::Failed,
            _ => ToolStatus::Running,
        }
    }

    pub fn running_action_summary(&self) -> String {
        let name = self.display_name();
        let lower = compact_tool_name(name);
        if self.kind.as_deref() == Some("execute") || is_command_tool_name(&lower) {
            if let Some(cmd) = extract_command_line(self.args.as_ref()) {
                return format!("执行命令：{cmd}");
            }
            if let Some(title) = self.title.as_deref().filter(|s| !s.trim().is_empty()) {
                return format!("执行：{title}");
            }
            return format!("执行命令：{name}");
        }
        if matches!(self.kind.as_deref(), Some("edit" | "delete" | "move"))
            || is_file_mutating_tool_name(&lower)
        {
            if let Some(path) = self
                .locations
                .first()
                .cloned()
                .or_else(|| extract_target_path(self.args.as_ref()))
            {
                return format!("编辑 {path}");
            }
            return format!("编辑文件：{name}");
        }
        if (matches!(self.kind.as_deref(), Some("read" | "search")) || is_read_tool_name(&lower))
            && let Some(target) = self
                .locations
                .first()
                .cloned()
                .or_else(|| extract_target_path(self.args.as_ref()))
                .or_else(|| self.title.clone())
        {
            return format!("读取：{target}");
        }
        if let Some(title) = self.title.as_deref().filter(|s| !s.trim().is_empty()) {
            return format!("调用工具：{title}");
        }
        format!("调用工具：{name}")
    }
}

/// Projects an accumulated ACP [`AgyToolCallUpdate`] into a unified workbench [`ToolCallRecord`]
/// plus any confirmed [`UnifiedDiffFile`] changes extracted from ACP `type == "diff"` content blocks.
pub fn build_agy_tool_call_record(
    item_id: &str,
    tool: &AgyToolCallUpdate,
    fallback_cwd: Option<&str>,
    duration_ms: Option<u64>,
) -> (ToolCallRecord, Vec<UnifiedDiffFile>) {
    build_acp_tool_call_record(
        item_id,
        tool,
        fallback_cwd,
        duration_ms,
        crate::harness::acp_profile::AGY_ACP_PROFILE.diff_null_old_text_is_new_file,
    )
}

/// Profile-aware variant of [`build_agy_tool_call_record`] honoring
/// [`crate::harness::acp_profile::AcpHarnessProfile::diff_null_old_text_is_new_file`].
pub fn build_acp_tool_call_record(
    item_id: &str,
    tool: &AgyToolCallUpdate,
    fallback_cwd: Option<&str>,
    duration_ms: Option<u64>,
    diff_null_old_text_is_new_file: bool,
) -> (ToolCallRecord, Vec<UnifiedDiffFile>) {
    let status = tool.tool_status();
    let confirmed = status.is_succeeded();
    let name = tool.display_name().to_string();
    let lower = compact_tool_name(&name);
    let output_text = extract_tool_output_text(tool.raw_output.as_ref(), &tool.content);
    let diff_files = extract_acp_diff_files(&tool.content, confirmed, diff_null_old_text_is_new_file);

    let cmd_line = extract_command_line(tool.args.as_ref());
    if tool.kind.as_deref() == Some("execute") || is_command_tool_name(&lower) || cmd_line.is_some()
    {
        let command = cmd_line
            .or_else(|| tool.title.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| name.clone());
        let cwd = extract_cwd(tool.args.as_ref()).or_else(|| fallback_cwd.map(str::to_string));
        let line_count = (!output_text.is_empty()).then(|| output_text.lines().count());
        let summary_raw = tool
            .args
            .as_ref()
            .and_then(|v| v.get("toolSummary").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&command);
        let parsed_exit_code = tool
            .raw_output
            .as_ref()
            .and_then(|v| {
                v.get("exitCode")
                    .or_else(|| v.get("exit_code"))
                    .and_then(Value::as_i64)
            })
            .and_then(|code| i32::try_from(code).ok());
        let record = ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Exec,
            tool_name: name,
            summary: crate::model::sanitize_single_line_summary(summary_raw),
            status,
            line_count,
            duration_ms,
            payload: ToolPayload::Command {
                command,
                output: output_text,
                exit_code: parsed_exit_code.or(match status {
                    ToolStatus::Succeeded => Some(0),
                    ToolStatus::Failed => Some(1),
                    ToolStatus::Running => None,
                }),
                cwd,
            },
            expanded: false,
        };
        return (record, diff_files);
    }

    if matches!(tool.kind.as_deref(), Some("edit" | "delete" | "move"))
        || is_file_mutating_tool_name(&lower)
        || !diff_files.is_empty()
    {
        let summary = if let Some(first) = diff_files.first() {
            if diff_files.len() > 1 {
                format!("{} 等 {} 个文件", first.path, diff_files.len())
            } else {
                first.path.clone()
            }
        } else if let Some(path) = tool
            .locations
            .first()
            .cloned()
            .or_else(|| extract_target_path(tool.args.as_ref()))
        {
            path
        } else {
            tool.title.clone().unwrap_or_else(|| name.clone())
        };
        let payload = if !diff_files.is_empty() {
            ToolPayload::Diff {
                files: diff_files.clone(),
            }
        } else {
            let detail = if !output_text.is_empty() {
                output_text
            } else if let Some(ref args) = tool.args {
                serde_json::to_string_pretty(args).unwrap_or_default()
            } else {
                String::new()
            };
            ToolPayload::Text { detail }
        };
        let confirmed_changes = if confirmed { diff_files } else { Vec::new() };
        let record = ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Edit,
            tool_name: name,
            summary,
            status,
            line_count: None,
            duration_ms,
            payload,
            expanded: false,
        };
        return (record, confirmed_changes);
    }

    if matches!(tool.kind.as_deref(), Some("read" | "search")) || is_read_tool_name(&lower) {
        let target = tool
            .locations
            .first()
            .cloned()
            .or_else(|| extract_target_path(tool.args.as_ref()))
            .or_else(|| tool.title.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| name.clone());
        let line_count = (!output_text.is_empty()).then(|| output_text.lines().count());
        let record = ToolCallRecord {
            id: item_id.to_string(),
            category: ToolCategory::Read,
            tool_name: name,
            summary: target.clone(),
            status,
            line_count,
            duration_ms,
            payload: ToolPayload::ReadResult {
                path: target,
                line_range: None,
                preview: output_text,
            },
            expanded: false,
        };
        return (record, Vec::new());
    }

    let category = if tool.kind.as_deref() == Some("fetch")
        || lower.contains("web")
        || lower.contains("url")
        || lower.contains("fetch")
    {
        ToolCategory::Web
    } else {
        ToolCategory::Agent
    };
    let detail = if !output_text.is_empty() {
        output_text
    } else if let Some(ref args) = tool.args {
        serde_json::to_string_pretty(args).unwrap_or_default()
    } else {
        String::new()
    };
    let line_count = (!detail.is_empty()).then(|| detail.lines().count());
    let summary = tool
        .title
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| name.clone());
    let record = ToolCallRecord {
        id: item_id.to_string(),
        category,
        tool_name: name,
        summary,
        status,
        line_count,
        duration_ms,
        payload: ToolPayload::Text { detail },
        expanded: false,
    };
    (record, Vec::new())
}

/// Projected ACP `session/update` notification variants (`M3-01`).
#[derive(Debug, Clone, PartialEq)]
pub enum AgySessionUpdate {
    UserText {
        text: String,
        message_id: Option<String>,
    },
    AgentText {
        text: String,
        message_id: Option<String>,
    },
    AgentThought {
        text: String,
        message_id: Option<String>,
    },
    ToolCall(AgyToolCallUpdate),
    ToolUpdate(AgyToolCallUpdate),
    UsageContext { used: u64, size: u64 },
    ConfigUpdate { config_options: Vec<AgyConfigOption> },
    ModeUpdate { current_mode_id: String },
    SessionInfo { title: Option<String> },
    /// Standard ACP `sessionUpdate: "plan"` snapshot (`V3-12`).
    Plan { entries: Vec<AgyPlanEntry> },
    /// Standard ACP `sessionUpdate: "available_commands_update"` slash command catalog (`V3-10`).
    AvailableCommands { commands: Vec<AgySlashCommand> },
    /// Control/metadata `session/update` variants not yet specialized.
    Other { kind: String, raw: Value },
}

impl AgySessionUpdate {
    /// Returns `true` ONLY for historical transcript content frames replayed during ACP
    /// `session/load` that must be discarded to avoid duplicating persisted SQLite rows.
    ///
    /// Exhaustive match intentionally ensures control/metadata variants (including `Plan`,
    /// `AvailableCommands`, `Other`, mode/config/usage/session info) are preserved.
    pub fn is_historical_replay_frame(&self) -> bool {
        match self {
            Self::UserText { .. }
            | Self::AgentText { .. }
            | Self::AgentThought { .. }
            | Self::ToolCall(_)
            | Self::ToolUpdate(_) => true,
            Self::UsageContext { .. }
            | Self::ConfigUpdate { .. }
            | Self::ModeUpdate { .. }
            | Self::SessionInfo { .. }
            | Self::Plan { .. }
            | Self::AvailableCommands { .. }
            | Self::Other { .. } => false,
        }
    }
}

/// One permission option advertised in ACP `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPermissionOption {
    pub option_id: String,
    pub name: String,
    /// `allow_once`, `allow_always`, `allow_session`, `reject_once`, `reject_always`.
    pub kind: String,
}

impl AgyPermissionOption {
    pub fn is_allow(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "allow_once" | "allow_always" | "allow_session"
        )
    }

    pub fn is_reject(&self) -> bool {
        matches!(self.kind.as_str(), "reject_once" | "reject_always")
    }
}

/// Parsed ACP `session/request_permission` bidirectional request (`M3-02`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgyPermissionRequest {
    pub request_id: Value,
    pub request_key: String,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub tool_name: String,
    pub tool_title: Option<String>,
    pub tool_kind: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub description: Option<String>,
    pub diff_files: Vec<UnifiedDiffFile>,
    pub options: Vec<AgyPermissionOption>,
}

impl AgyPermissionRequest {
    /// Converts this ACP permission request into a unified inline approval card while
    /// preserving the action summary, diff/command details, and available permission options.
    pub fn to_interaction_card(
        &self,
        interaction_id: String,
        related_tool_id: Option<String>,
    ) -> (InteractionCard, PendingInteractionRef) {
        let display_name = self
            .tool_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.tool_name);
        let lower = compact_tool_name(&self.tool_name);
        let target = if self.tool_kind.as_deref() == Some("execute") || self.command.is_some() {
            ApprovalTargetKind::Command
        } else if matches!(self.tool_kind.as_deref(), Some("edit" | "delete" | "move"))
            || is_file_mutating_tool_name(&lower)
            || !self.diff_files.is_empty()
        {
            ApprovalTargetKind::FileChange
        } else {
            ApprovalTargetKind::Permissions
        };

        let mut reason_parts = Vec::new();
        if let Some(ref desc) = self.description
            && !desc.trim().is_empty()
            && self.command.as_deref() != Some(desc.as_str())
        {
            reason_parts.push(desc.trim().to_string());
        }
        if !self.options.is_empty() {
            let labels: Vec<String> = self
                .options
                .iter()
                .map(|o| format!("{} ({})", o.name, o.kind))
                .collect();
            reason_parts.push(format!("权限选项：{}", labels.join(" / ")));
        }

        let summary = match target {
            ApprovalTargetKind::Command => match self.command.as_deref() {
                Some(cmd) if !cmd.trim().is_empty() => format!("批准执行 {cmd}"),
                _ => format!("批准执行 {display_name}"),
            },
            ApprovalTargetKind::FileChange => match self.diff_files.as_slice() {
                [single] => format!("批准修改 {}", single.path),
                [first, rest @ ..] => {
                    format!("批准修改 {} 等 {} 个文件", first.path, rest.len() + 1)
                }
                [] => format!("批准文件改动：{display_name}"),
            },
            _ => format!("批准 agy 工具权限：{display_name}"),
        };

        let title = match target {
            ApprovalTargetKind::Command => format!("agy 命令审批 · {display_name}"),
            ApprovalTargetKind::FileChange => format!("agy 文件改动审批 · {display_name}"),
            _ => format!("agy 权限审批 · {display_name}"),
        };

        let mut preview_files = self.diff_files.clone();
        for f in &mut preview_files {
            // Pending approval previews must never be marked confirmed.
            f.confirmed = false;
        }

        let card = InteractionCard {
            id: interaction_id.clone(),
            related_tool_id,
            title,
            summary: summary.clone(),
            payload: InteractionPayload::Approval(ApprovalDetail {
                target,
                command: self.command.clone(),
                cwd: self.cwd.clone(),
                diff_files: preview_files,
                reason: (!reason_parts.is_empty()).then(|| reason_parts.join("\n")),
            }),
            resolution: None,
        };
        let pending = PendingInteractionRef {
            id: interaction_id,
            kind: PendingInteractionKind::Approval,
            summary,
        };
        (card, pending)
    }

    /// Builds the exact ACP `RequestPermissionResponse` for `resolution`.
    pub fn build_response(&self, resolution: &InteractionResolution) -> ServerRequestResponse {
        match resolution {
            InteractionResolution::Approved { .. } => {
                let chosen = self
                    .options
                    .iter()
                    .find(|o| o.kind == "allow_once")
                    .or_else(|| self.options.iter().find(|o| o.kind == "allow_session"))
                    .or_else(|| self.options.iter().find(|o| o.kind == "allow_always"))
                    .or_else(|| self.options.iter().find(|o| o.is_allow()));
                if let Some(opt) = chosen {
                    ServerRequestResponse::Result(json!({
                        "outcome": {
                            "outcome": "selected",
                            "optionId": opt.option_id,
                        }
                    }))
                } else {
                    Self::cancel_response()
                }
            }
            InteractionResolution::Rejected { .. } => {
                let chosen = self
                    .options
                    .iter()
                    .find(|o| o.kind == "reject_once")
                    .or_else(|| self.options.iter().find(|o| o.kind == "reject_always"))
                    .or_else(|| self.options.iter().find(|o| o.is_reject()));
                if let Some(opt) = chosen {
                    ServerRequestResponse::Result(json!({
                        "outcome": {
                            "outcome": "selected",
                            "optionId": opt.option_id,
                        }
                    }))
                } else {
                    Self::cancel_response()
                }
            }
            InteractionResolution::Cancelled
            | InteractionResolution::Settled { .. }
            | InteractionResolution::Submitted { .. }
            | InteractionResolution::SubmittedMulti { .. } => Self::cancel_response(),
        }
    }

    /// Selects the preferred option ID for automatic full-access approval (`A-02` / P1-7):
    /// first `kind == "allow_once"`, falling back to first `kind == "allow_always"`.
    pub fn select_auto_allow_option_id(&self) -> Option<&str> {
        self.options
            .iter()
            .find(|o| o.kind == "allow_once")
            .or_else(|| self.options.iter().find(|o| o.kind == "allow_always"))
            .map(|o| o.option_id.as_str())
    }

    /// Standard ACP selected response (`{"outcome": {"outcome": "selected", "optionId": ...}}`).
    pub fn selected_response(option_id: &str) -> ServerRequestResponse {
        ServerRequestResponse::Result(json!({
            "outcome": {
                "outcome": "selected",
                "optionId": option_id,
            }
        }))
    }

    /// Standard ACP cancelled response (`{"outcome": {"outcome": "cancelled"}}`).
    pub fn cancel_response() -> ServerRequestResponse {
        ServerRequestResponse::Result(json!({
            "outcome": { "outcome": "cancelled" }
        }))
    }
}

/// One choice option inside an ACP `elicitation/create` form field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyElicitationOption {
    pub const_value: String,
    pub label: String,
    pub description: Option<String>,
}

/// One field extracted from an ACP `elicitation/create` `requestedSchema.properties`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyElicitationField {
    pub key: String,
    pub other_key: Option<String>,
    pub prompt: String,
    pub multi_select: bool,
    pub is_secret: bool,
    pub optional: bool,
    pub options: Vec<AgyElicitationOption>,
}

/// Parsed ACP `elicitation/create` bidirectional request (`M3-02`).
#[derive(Debug, Clone, PartialEq)]
pub struct AgyElicitationRequest {
    pub request_id: Value,
    pub request_key: String,
    pub session_id: String,
    pub tool_call_id: Option<String>,
    pub mode: String,
    pub title: String,
    pub message: String,
    pub url: Option<String>,
    pub fields: Vec<AgyElicitationField>,
}

impl AgyElicitationRequest {
    /// Maps this ACP `elicitation/create` request into a unified inline structured question card
    /// (single-select, multi-select, free-text, or multi-field form).
    pub fn to_interaction_card(
        &self,
        interaction_id: String,
        related_tool_id: Option<String>,
    ) -> (InteractionCard, PendingInteractionRef) {
        if self.mode == "url" {
            let mut reason_parts = Vec::new();
            if !self.message.trim().is_empty() {
                reason_parts.push(self.message.trim().to_string());
            }
            if let Some(ref url) = self.url
                && !url.trim().is_empty()
            {
                reason_parts.push(format!("链接：{url}"));
            }
            let summary = if !self.message.trim().is_empty() {
                self.message.trim().to_string()
            } else {
                self.title.clone()
            };
            let card = InteractionCard {
                id: interaction_id.clone(),
                related_tool_id,
                title: self.title.clone(),
                summary: summary.clone(),
                payload: InteractionPayload::Approval(ApprovalDetail {
                    target: ApprovalTargetKind::Elicitation,
                    command: None,
                    cwd: None,
                    diff_files: Vec::new(),
                    reason: (!reason_parts.is_empty()).then(|| reason_parts.join("\n")),
                }),
                resolution: None,
            };
            let pending = PendingInteractionRef {
                id: interaction_id,
                kind: PendingInteractionKind::Approval,
                summary,
            };
            return (card, pending);
        }

        let (title, prompt, multi_select, options, allow_free_text, is_secret, prompts) =
            if let [single] = self.fields.as_slice() {
                let options: Vec<QuestionOption> = single
                    .options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| QuestionOption {
                        id: format!("opt-{idx}"),
                        label: opt.label.clone(),
                        description: opt.description.clone(),
                    })
                    .collect();
                let allow_free_text = single.other_key.is_some() || options.is_empty();
                (
                    self.title.clone(),
                    single.prompt.clone(),
                    single.multi_select,
                    options,
                    allow_free_text,
                    single.is_secret,
                    Vec::new(),
                )
            } else if !self.fields.is_empty() {
                let prompt = self
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(fi, f)| format!("{}. {}", fi + 1, f.prompt))
                    .collect::<Vec<_>>()
                    .join("\n");
                let prompts: Vec<QuestionPromptItem> = self
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(fi, f)| {
                        let opts: Vec<QuestionOption> = f
                            .options
                            .iter()
                            .enumerate()
                            .map(|(oi, opt)| QuestionOption {
                                id: format!("q{fi}-opt-{oi}"),
                                label: opt.label.clone(),
                                description: opt.description.clone(),
                            })
                            .collect();
                        let allow_free_text = f.other_key.is_some() || opts.is_empty();
                        QuestionPromptItem {
                            id: f.key.clone(),
                            header: f.key.clone(),
                            question: f.prompt.clone(),
                            is_multi_select: f.multi_select,
                            options: opts,
                            allow_free_text,
                            multiline: false,
                            free_text_placeholder: Some(if f.is_secret {
                                "输入敏感回答…".to_string()
                            } else {
                                "输入文本回答或补充说明…".to_string()
                            }),
                            selected_option_ids: Vec::new(),
                            draft_free_text: String::new(),
                        }
                    })
                    .collect();
                let is_secret = self.fields.iter().any(|f| f.is_secret);
                (
                    self.title.clone(),
                    prompt,
                    false,
                    Vec::new(),
                    false,
                    is_secret,
                    prompts,
                )
            } else {
                let prompt = if !self.message.trim().is_empty() {
                    self.message.clone()
                } else {
                    self.title.clone()
                };
                (
                    self.title.clone(),
                    prompt,
                    false,
                    Vec::new(),
                    true,
                    false,
                    Vec::new(),
                )
            };

        let summary = prompt
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(str::trim)
            .unwrap_or(&title)
            .to_string();

        let card = InteractionCard {
            id: interaction_id.clone(),
            related_tool_id,
            title,
            summary: summary.clone(),
            payload: InteractionPayload::Question(QuestionDetail {
                prompt,
                multi_select,
                options,
                allow_free_text,
                multiline: false,
                free_text_placeholder: Some(if is_secret {
                    "输入敏感回答…".to_string()
                } else {
                    "输入文本回答或补充说明…".to_string()
                }),
                draft_selected: Vec::new(),
                draft_free_text: String::new(),
                prompts,
            }),
            resolution: None,
        };
        let pending = PendingInteractionRef {
            id: interaction_id,
            kind: PendingInteractionKind::Question,
            summary,
        };
        (card, pending)
    }

    /// Builds the exact ACP `CreateElicitationResponse` for `resolution`.
    pub fn build_response(&self, resolution: &InteractionResolution) -> ServerRequestResponse {
        match resolution {
            InteractionResolution::Approved { .. } if self.mode == "url" => {
                ServerRequestResponse::Result(json!({ "action": "accept" }))
            }
            InteractionResolution::Rejected { .. } => {
                ServerRequestResponse::Result(json!({ "action": "decline" }))
            }
            InteractionResolution::Submitted {
                selected_options,
                free_text,
            } => {
                let mut content = serde_json::Map::new();
                let trimmed_free = free_text
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                if let [single] = self.fields.as_slice() {
                    if single.options.is_empty() {
                        content.insert(
                            single.key.clone(),
                            Value::String(trimmed_free.unwrap_or("").to_string()),
                        );
                    } else {
                        let resolved: Vec<String> = selected_options
                            .iter()
                            .filter_map(|opt_id| {
                                opt_id
                                    .strip_prefix("opt-")
                                    .and_then(|n| n.parse::<usize>().ok())
                                    .and_then(|idx| single.options.get(idx))
                                    .map(|o| o.const_value.clone())
                                    .or_else(|| {
                                        single
                                            .options
                                            .iter()
                                            .find(|o| o.const_value == *opt_id || o.label == *opt_id)
                                            .map(|o| o.const_value.clone())
                                    })
                            })
                            .collect();
                        if single.multi_select {
                            content.insert(
                                single.key.clone(),
                                Value::Array(resolved.into_iter().map(Value::String).collect()),
                            );
                        } else if let Some(first) = resolved.into_iter().next() {
                            content.insert(single.key.clone(), Value::String(first));
                        }
                        if let Some(ref other_key) = single.other_key {
                            content.insert(
                                other_key.clone(),
                                Value::String(trimmed_free.unwrap_or("").to_string()),
                            );
                        }
                    }
                } else if !self.fields.is_empty() {
                    let mut per_field: Vec<Vec<String>> = vec![Vec::new(); self.fields.len()];
                    for opt_id in selected_options {
                        if let Some((q_part, o_part)) = opt_id.split_once("-opt-")
                            && let Some(fi) =
                                q_part.strip_prefix('q').and_then(|n| n.parse::<usize>().ok())
                            && let Ok(oi) = o_part.parse::<usize>()
                            && let Some(field) = self.fields.get(fi)
                            && let Some(opt) = field.options.get(oi)
                        {
                            per_field[fi].push(opt.const_value.clone());
                        }
                    }
                    let free_target_fi = self
                        .fields
                        .iter()
                        .position(|f| f.options.is_empty() || f.other_key.is_some());
                    for (fi, (field, values)) in self.fields.iter().zip(per_field).enumerate() {
                        if field.options.is_empty() {
                            let val = if free_target_fi == Some(fi) {
                                trimmed_free.unwrap_or("")
                            } else {
                                ""
                            };
                            content.insert(field.key.clone(), Value::String(val.to_string()));
                        } else {
                            if field.multi_select {
                                content.insert(
                                    field.key.clone(),
                                    Value::Array(values.into_iter().map(Value::String).collect()),
                                );
                            } else if let Some(first) = values.into_iter().next() {
                                content.insert(field.key.clone(), Value::String(first));
                            }
                            if let Some(ref other_key) = field.other_key {
                                let other_val = if free_target_fi == Some(fi) {
                                    trimmed_free.unwrap_or("")
                                } else {
                                    ""
                                };
                                content.insert(
                                    other_key.clone(),
                                    Value::String(other_val.to_string()),
                                );
                            }
                        }
                    }
                } else if let Some(text) = trimmed_free {
                    content.insert("value".to_string(), Value::String(text.to_string()));
                }

                ServerRequestResponse::Result(json!({
                    "action": "accept",
                    "content": Value::Object(content),
                }))
            }
            InteractionResolution::SubmittedMulti { answers } => {
                let mut content = serde_json::Map::new();
                for (fi, field) in self.fields.iter().enumerate() {
                    let ans = answers
                        .iter()
                        .find(|a| a.prompt_id == field.key)
                        .or_else(|| answers.get(fi));
                    let trimmed_free = ans
                        .and_then(|a| a.free_text.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if field.options.is_empty() {
                        content.insert(
                            field.key.clone(),
                            Value::String(trimmed_free.unwrap_or("").to_string()),
                        );
                    } else {
                        let resolved: Vec<String> = ans
                            .map(|a| {
                                a.selected_options
                                    .iter()
                                    .filter_map(|opt_id| {
                                        opt_id
                                            .split_once("-opt-")
                                            .and_then(|(_, o_part)| o_part.parse::<usize>().ok())
                                            .or_else(|| {
                                                opt_id
                                                    .strip_prefix("opt-")
                                                    .and_then(|n| n.parse::<usize>().ok())
                                            })
                                            .and_then(|oi| field.options.get(oi))
                                            .map(|o| o.const_value.clone())
                                            .or_else(|| {
                                                field
                                                    .options
                                                    .iter()
                                                    .find(|o| {
                                                        o.const_value == *opt_id
                                                            || o.label == *opt_id
                                                    })
                                                    .map(|o| o.const_value.clone())
                                            })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        if field.multi_select {
                            content.insert(
                                field.key.clone(),
                                Value::Array(resolved.into_iter().map(Value::String).collect()),
                            );
                        } else if let Some(first) = resolved.into_iter().next() {
                            content.insert(field.key.clone(), Value::String(first));
                        }
                        if let Some(ref other_key) = field.other_key {
                            content.insert(
                                other_key.clone(),
                                Value::String(trimmed_free.unwrap_or("").to_string()),
                            );
                        }
                    }
                }
                ServerRequestResponse::Result(json!({
                    "action": "accept",
                    "content": Value::Object(content),
                }))
            }
            InteractionResolution::Cancelled
            | InteractionResolution::Settled { .. }
            | InteractionResolution::Approved { .. } => Self::cancel_response(),
        }
    }

    /// Standard ACP cancelled response (`{"action": "cancel"}`).
    pub fn cancel_response() -> ServerRequestResponse {
        ServerRequestResponse::Result(json!({ "action": "cancel" }))
    }
}

/// Typed inbound events emitted by [`AgyClient`].
#[derive(Debug, Clone, PartialEq)]
pub enum AgyEvent {
    SessionUpdate {
        session_id: String,
        update: AgySessionUpdate,
    },
    PromptCompleted {
        request_id: i64,
        session_id: String,
        stop_reason: String,
        usage: Option<AgyPromptUsage>,
        /// Native ACP `messageId` returned by `session/prompt` when advertised (`V3-19`).
        message_id: Option<String>,
        error: Option<HarnessError>,
    },
    PermissionRequested(Box<AgyPermissionRequest>),
    ElicitationRequested(Box<AgyElicitationRequest>),
    ServerRequestRejected {
        request_id: Value,
        session_id: Option<String>,
        method: String,
        reason: String,
    },
    TransportClosed {
        reason: String,
        recent_stderr: Vec<String>,
    },
}

impl AgyEvent {
    /// Returns `true` ONLY for historical transcript replay frames that should be dropped
    /// while ACP `session/load` is replaying prior conversation turns.
    pub fn is_session_load_replay_frame(&self) -> bool {
        match self {
            Self::SessionUpdate { update, .. } => update.is_historical_replay_frame(),
            Self::PermissionRequested(_)
            | Self::ElicitationRequested(_)
            | Self::ServerRequestRejected { .. }
            | Self::PromptCompleted { .. }
            | Self::TransportClosed { .. } => false,
        }
    }
}

type ActiveSessionLoadEvents = Arc<Mutex<Option<(i64, Sender<AgyEvent>)>>>;

struct ActiveSessionLoadGuard<'a> {
    slot: &'a AtomicI64,
    events_slot: &'a ActiveSessionLoadEvents,
    rpc_id: i64,
}

impl Drop for ActiveSessionLoadGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .slot
            .compare_exchange(self.rpc_id, 0, Ordering::AcqRel, Ordering::Relaxed);
        if let Ok(mut guard) = self.events_slot.lock()
            && guard.as_ref().is_some_and(|(id, _)| *id == self.rpc_id)
        {
            *guard = None;
        }
    }
}

/// RAII guard that suppresses either asynchronous ACP `session/update(config_option_update)`
/// OR `session/update(current_mode_update)` notifications while a matching synchronous config
/// or mode update is in flight (`P1-R6-02`, `P1-R7-01`, `P1-R7-02`, `P1-R8-03`).
#[derive(Debug)]
pub struct AgyConfigUpdateSuppressionGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for AgyConfigUpdateSuppressionGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Result of [`AgyClient::session_set_mode`], reporting whether a non-Agy ACP adapter fell back
/// to `session/set_config_option("mode", ...)` (`P1-R10-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AgySetModeOutcome {
    pub used_config_option_fallback: bool,
}

struct PendingAgyServerRequestSlot {
    raw_id: Value,
    cancel_response: ServerRequestResponse,
}

type PendingRpcMap = Arc<Mutex<HashMap<i64, Sender<Result<Value, HarnessError>>>>>;
type InFlightPromptMap = Arc<Mutex<HashMap<i64, String>>>;
type PendingServerRequestMap = Arc<Mutex<HashMap<String, PendingAgyServerRequestSlot>>>;

enum WriterCommand {
    Line(String),
    Shutdown,
}

static AGY_CLIENT_INSTANCE_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

/// Non-blocking line-delimited JSON-RPC 2.0 ACP stdio client parameterized by [`AcpHarnessProfile`]
/// (hosts both `agy acp --stdio` and `opencode acp`).
pub struct AgyClient {
    harness: HarnessKind,
    client_instance_id: String,
    process: Option<ManagedProcessTree>,
    writer_tx: Option<Sender<WriterCommand>>,
    event_rx: Receiver<AgyEvent>,
    stop_reader: Option<Sender<()>>,
    pending_rpc: PendingRpcMap,
    in_flight_prompts: InFlightPromptMap,
    pending_server_requests: PendingServerRequestMap,
    /// Whether this `agy acp --stdio` process was spawned with `--dangerously-skip-permissions` (`WO-002`).
    launched_with_skip_permissions: bool,
    /// Native ACP `modes.availableModes` IDs reported by `session/new` or `session/load`.
    acp_available_mode_ids: Arc<Mutex<Vec<String>>>,
    /// Latest session mode ID reported by ACP (`session/new`, `session/load`, `session/set_mode`,
    /// or `session/update` mode/config updates), used to guard full-access auto-approval against `plan`.
    acp_reported_mode: Arc<Mutex<Option<String>>>,
    /// Latest active model ID reported by ACP (`session/new`, `session/load`,
    /// `session/set_config_option`, or `session/update` config updates).
    acp_reported_model: Arc<Mutex<Option<String>>>,
    /// Model family bound to this client's opened ACP session (`WO-175`).
    opened_model_family: Arc<Mutex<Option<AgyModelFamily>>>,
    /// Non-zero JSON-RPC request ID while `session/load` is in flight so the reader thread
    /// drops historical transcript replay frames strictly before the `session/load` response
    /// arrives on stdout without touching the bounded event channel.
    active_session_load_rpc_id: Arc<AtomicI64>,
    /// Dedicated pre-response event sender active strictly while `session/load` is in flight
    /// (`P1-R15-01`): routes pre-response non-replay events into `retained_events` and drops
    /// strictly before waking the RPC waiter so post-response events stay in `event_rx`.
    active_session_load_events: ActiveSessionLoadEvents,
    /// Scoped suppression counter for asynchronous `session/update(config_option_update)`
    /// notifications during synchronous `session/set_config_option` updates (`P1-R6-02`,
    /// `P1-R7-01`, `P1-R8-03`).
    suppress_config_updates: Arc<AtomicUsize>,
    /// Scoped suppression counter for asynchronous `session/update(current_mode_update)`
    /// notifications during synchronous `session/set_mode` updates (`P1-R7-02`, `P1-R8-03`).
    suppress_mode_updates: Arc<AtomicUsize>,
    #[cfg(test)]
    suppress_config_activation_count: Arc<AtomicUsize>,
    #[cfg(test)]
    suppress_mode_activation_count: Arc<AtomicUsize>,
    /// Set by [`AgyClient::shutdown_and_join_reader`] so the reader loop does not synthesize a
    /// spurious `TransportClosed` event when an idle client is intentionally recycled (`P1-R11-03`).
    suppress_transport_closed: Arc<std::sync::atomic::AtomicBool>,
    next_id: AtomicI64,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl AgyClient {
    /// Spawns an ACP subprocess (`agy acp --stdio`, `opencode acp`, or a custom fixture binary)
    /// inside a Windows Job Object and starts independent stdio reader, writer, and stderr drain threads.
    pub fn spawn(config: &AgyLaunchConfig) -> Result<Self, HarnessError> {
        let mut cmd = build_spawn_command(config);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let label = config.harness.label();
        let mut tree = ManagedProcessTree::spawn(&mut cmd)
            .map_err(|err| HarnessError::new(format!("启动 {label} ACP 进程失败：{err}")))?;
        let (stdin, stdout, stderr) = tree.take_stdio();
        let stdin = stdin.ok_or_else(|| HarnessError::new(format!("failed to capture {label} stdin")))?;
        let stdout = stdout.ok_or_else(|| HarnessError::new(format!("failed to capture {label} stdout")))?;

        Ok(Self::from_streams(
            config.harness,
            Some(tree),
            stdout,
            stdin,
            stderr,
            config.has_skip_permissions(),
        ))
    }

    /// Constructs an [`AgyClient`] over arbitrary `Read` + `Write` streams for deterministic tests.
    pub fn from_io<R, W>(reader: R, writer: W) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_io_for_harness(HarnessKind::Agy, reader, writer)
    }

    /// Constructs an [`AgyClient`] for a specific ACP [`HarnessKind`] over arbitrary `Read` + `Write` streams.
    pub fn from_io_for_harness<R, W>(harness: HarnessKind, reader: R, writer: W) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_streams(harness, None, reader, writer, None::<std::io::Empty>, false)
    }

    #[cfg(test)]
    pub fn from_io_with_skip_permissions<R, W>(
        reader: R,
        writer: W,
        launched_with_skip_permissions: bool,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        Self::from_streams(
            HarnessKind::Agy,
            None,
            reader,
            writer,
            None::<std::io::Empty>,
            launched_with_skip_permissions,
        )
    }

    fn from_streams<R, W, E>(
        harness: HarnessKind,
        process: Option<ManagedProcessTree>,
        reader: R,
        writer: W,
        stderr: Option<E>,
        launched_with_skip_permissions: bool,
    ) -> Self
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        E: Read + Send + 'static,
    {
        let profile = AcpHarnessProfile::for_harness(harness).unwrap_or(&AGY_ACP_PROFILE);
        let normalize_opencode_raw_output = profile.normalize_opencode_raw_output;
        let (writer_tx, writer_rx) = flume::bounded::<WriterCommand>(DEFAULT_WRITER_QUEUE_CAPACITY);
        let (event_tx, event_rx) = flume::bounded::<AgyEvent>(DEFAULT_EVENT_QUEUE_CAPACITY);
        let (event_tx, stop_reader) = super::ReaderEvents::new(event_tx);
        let pending_rpc: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let in_flight_prompts: InFlightPromptMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_server_requests: PendingServerRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let active_session_load_rpc_id = Arc::new(AtomicI64::new(0));
        let active_session_load_events: ActiveSessionLoadEvents = Arc::new(Mutex::new(None));
        let suppress_config_updates = Arc::new(AtomicUsize::new(0));
        let suppress_mode_updates = Arc::new(AtomicUsize::new(0));
        let suppress_transport_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

        let stderr_thread = stderr.map(|err_stream| {
            let buf_ref = Arc::clone(&stderr_lines);
            thread::Builder::new()
                .name("agy-acp-stderr".to_string())
                .spawn(move || {
                    let mut br = BufReader::new(err_stream);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match br.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                                if !trimmed.is_empty()
                                    && let Ok(mut guard) = buf_ref.lock()
                                {
                                    if guard.len() >= MAX_STDERR_LINES {
                                        guard.pop_front();
                                    }
                                    guard.push_back(trimmed);
                                }
                            }
                        }
                    }
                })
                .expect("failed to spawn agy-acp-stderr thread")
        });

        let writer_thread = thread::Builder::new()
            .name("agy-acp-writer".to_string())
            .spawn(move || {
                let mut bw = BufWriter::new(writer);
                while let Ok(cmd) = writer_rx.recv() {
                    match cmd {
                        WriterCommand::Line(line) => {
                            if bw.write_all(line.as_bytes()).is_err()
                                || bw.write_all(b"\n").is_err()
                                || bw.flush().is_err()
                            {
                                break;
                            }
                        }
                        WriterCommand::Shutdown => break,
                    }
                }
            })
            .expect("failed to spawn agy-acp-writer thread");

        let reader_pending_rpc = Arc::clone(&pending_rpc);
        let reader_in_flight = Arc::clone(&in_flight_prompts);
        let reader_pending_srv = Arc::clone(&pending_server_requests);
        let reader_active_load_id = Arc::clone(&active_session_load_rpc_id);
        let reader_active_load_events = Arc::clone(&active_session_load_events);
        let reader_suppress_config_updates = Arc::clone(&suppress_config_updates);
        let reader_suppress_mode_updates = Arc::clone(&suppress_mode_updates);
        let reader_suppress_transport_closed = Arc::clone(&suppress_transport_closed);
        let reader_writer_tx = writer_tx.clone();
        let reader_stderr = Arc::clone(&stderr_lines);
        let reader_thread = thread::Builder::new()
            .name("agy-acp-reader".to_string())
            .spawn(move || {
                run_reader_loop(
                    reader,
                    reader_pending_rpc,
                    reader_in_flight,
                    reader_pending_srv,
                    reader_active_load_id,
                    reader_active_load_events,
                    reader_suppress_config_updates,
                    reader_suppress_mode_updates,
                    reader_suppress_transport_closed,
                    reader_writer_tx,
                    event_tx,
                    reader_stderr,
                    normalize_opencode_raw_output,
                );
            })
            .expect("failed to spawn agy-acp-reader thread");

        let boot_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let seq = AGY_CLIENT_INSTANCE_SEQ.fetch_add(1, Ordering::Relaxed);
        let client_instance_id = format!("{boot_ms:x}-{seq}");

        Self {
            harness: profile.kind,
            client_instance_id,
            process,
            writer_tx: Some(writer_tx),
            event_rx,
            stop_reader: Some(stop_reader),
            pending_rpc,
            in_flight_prompts,
            pending_server_requests,
            launched_with_skip_permissions,
            acp_available_mode_ids: Arc::new(Mutex::new(Vec::new())),
            acp_reported_mode: Arc::new(Mutex::new(None)),
            acp_reported_model: Arc::new(Mutex::new(None)),
            opened_model_family: Arc::new(Mutex::new(None)),
            active_session_load_rpc_id,
            active_session_load_events,
            suppress_config_updates,
            suppress_mode_updates,
            #[cfg(test)]
            suppress_config_activation_count: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            suppress_mode_activation_count: Arc::new(AtomicUsize::new(0)),
            suppress_transport_closed,
            next_id: AtomicI64::new(1),
            stderr_lines,
            reader_thread: Some(reader_thread),
            writer_thread: Some(writer_thread),
            stderr_thread,
        }
    }

    /// Returns the ACP [`HarnessKind`] backed by this client (`Agy` or `OpenCode`).
    pub fn harness(&self) -> HarnessKind {
        self.harness
    }

    /// Returns the static [`AcpHarnessProfile`] for this client.
    pub fn profile(&self) -> &'static AcpHarnessProfile {
        AcpHarnessProfile::for_harness(self.harness).unwrap_or(&AGY_ACP_PROFILE)
    }

    /// Returns the process-unique instance identifier for this `AgyClient`, preventing
    /// `next_id` collisions after cold-resume reconnection (`WO-160`).
    pub fn client_instance_id(&self) -> &str {
        &self.client_instance_id
    }

    /// Returns `true` if this `AgyClient` process was spawned with `--dangerously-skip-permissions`.
    pub fn launched_with_skip_permissions(&self) -> bool {
        self.launched_with_skip_permissions
    }

    /// Returns the latest session mode ID reported by ACP (e.g. `"default"`, `"plan"`, `"auto"`).
    pub fn acp_reported_mode(&self) -> Option<String> {
        self.acp_reported_mode
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Updates the cached ACP-reported session mode ID.
    pub fn set_acp_reported_mode(&self, mode_id: Option<&str>) {
        if let Ok(mut guard) = self.acp_reported_mode.lock() {
            *guard = mode_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    /// Returns the latest active model ID reported by ACP (`session/new`, `session/load`,
    /// `session/set_config_option`, or `session/update` config updates).
    pub fn acp_reported_model(&self) -> Option<String> {
        self.acp_reported_model
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Updates the cached ACP-reported active model ID.
    pub fn set_acp_reported_model(&self, model_id: Option<&str>) {
        if let Ok(mut guard) = self.acp_reported_model.lock() {
            *guard = model_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    /// Returns the [`AgyModelFamily`] bound to this client's opened ACP session (`WO-175`).
    pub fn opened_model_family(&self) -> Option<AgyModelFamily> {
        self.opened_model_family
            .lock()
            .ok()
            .and_then(|guard| *guard)
    }

    /// Records the [`AgyModelFamily`] bound to this client's opened ACP session (`WO-175`).
    pub fn set_opened_model_family(&self, family: AgyModelFamily) {
        if let Ok(mut guard) = self.opened_model_family.lock() {
            *guard = Some(family);
        }
    }

    /// Restores or clears the recorded [`AgyModelFamily`] (used when rolling back a reused client).
    pub fn restore_opened_model_family(&self, family: Option<AgyModelFamily>) {
        if let Ok(mut guard) = self.opened_model_family.lock() {
            *guard = family;
        }
    }

    /// Suppresses ONLY asynchronous `session/update(config_option_update)` notifications on this
    /// client until the returned [`AgyConfigUpdateSuppressionGuard`] is dropped (`P1-R6-02`,
    /// `P1-R7-01`, `P1-R8-03`). Independent `current_mode_update` notifications are NOT dropped.
    pub fn suppress_config_option_updates(&self) -> AgyConfigUpdateSuppressionGuard {
        #[cfg(test)]
        self.suppress_config_activation_count
            .fetch_add(1, Ordering::AcqRel);
        self.suppress_config_updates.fetch_add(1, Ordering::AcqRel);
        AgyConfigUpdateSuppressionGuard {
            counter: Arc::clone(&self.suppress_config_updates),
        }
    }

    /// Suppresses ONLY asynchronous `session/update(current_mode_update)` notifications on this
    /// client until the returned [`AgyConfigUpdateSuppressionGuard`] is dropped (`P1-R7-02`,
    /// `P1-R8-03`). Independent `config_option_update` notifications are NOT dropped.
    pub fn suppress_mode_updates(&self) -> AgyConfigUpdateSuppressionGuard {
        #[cfg(test)]
        self.suppress_mode_activation_count
            .fetch_add(1, Ordering::AcqRel);
        self.suppress_mode_updates.fetch_add(1, Ordering::AcqRel);
        AgyConfigUpdateSuppressionGuard {
            counter: Arc::clone(&self.suppress_mode_updates),
        }
    }

    /// Non-blockingly drains events already queued in `event_rx`, discarding stale `ModeUpdate`
    /// notifications while preserving every non-`ModeUpdate` event in FIFO order (`P1-R16-01`).
    pub fn drain_queued_events_excluding_mode_updates(&self) -> Vec<AgyEvent> {
        let mut kept = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            if !matches!(
                ev,
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ModeUpdate { .. },
                    ..
                }
            ) {
                kept.push(ev);
            }
        }
        kept
    }

    /// Non-blockingly drains events already queued in `event_rx`, discarding stale `ConfigUpdate`
    /// notifications while preserving every non-`ConfigUpdate` event in FIFO order (`P1-R18-02`).
    pub fn drain_queued_events_excluding_config_updates(&self) -> Vec<AgyEvent> {
        let mut kept = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            if !matches!(
                ev,
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ConfigUpdate { .. },
                    ..
                }
            ) {
                kept.push(ev);
            }
        }
        kept
    }

    #[cfg(test)]
    pub fn test_suppression_activation_handles(&self) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
        (
            Arc::clone(&self.suppress_config_activation_count),
            Arc::clone(&self.suppress_mode_activation_count),
        )
    }

    fn record_acp_open_state(&self, parsed: &AgySessionOpenResult) {
        self.record_acp_available_modes(parsed.modes.as_ref());
        let mode_from_modes = parsed
            .modes
            .as_ref()
            .and_then(|m| m.current_mode_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mode_from_config = parsed
            .config_options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
            .map(|opt| opt.current_value.trim())
            .filter(|s| !s.is_empty());
        if let Some(mode) = mode_from_modes.or(mode_from_config) {
            self.set_acp_reported_mode(Some(mode));
        }
        if let Some(ref model) = parsed.current_model_id {
            self.set_acp_reported_model(Some(model));
        }
    }

    fn record_acp_available_modes(&self, modes: Option<&AgyModesState>) {
        let Some(modes) = modes else {
            return;
        };
        if let Ok(mut guard) = self.acp_available_mode_ids.lock() {
            *guard = modes
                .available_modes
                .iter()
                .map(|m| m.id.trim().to_string())
                .filter(|id| !id.is_empty())
                .collect();
        }
    }

    fn resolve_native_skip_permissions_mode_id(&self) -> Option<String> {
        self.acp_available_mode_ids.lock().ok().and_then(|ids| {
            ids.iter()
                .find(|id| AgyModeOption::is_dangerously_skip_permissions_mode_id(id))
                .cloned()
        })
    }

    pub fn event_receiver(&self) -> &Receiver<AgyEvent> {
        &self.event_rx
    }

    pub fn clone_event_receiver(&self) -> Receiver<AgyEvent> {
        self.event_rx.clone()
    }

    pub fn root_pid(&self) -> Option<u32> {
        self.process.as_ref().map(ManagedProcessTree::root_pid)
    }

    pub fn job(&self) -> Option<Arc<ProcessJob>> {
        self.process.as_ref().map(ManagedProcessTree::job)
    }

    pub fn alive_pids(&self) -> Result<Vec<u32>, JobError> {
        match self.process.as_ref() {
            Some(tree) => tree.alive_pids(),
            None => Ok(Vec::new()),
        }
    }

    pub fn is_alive(&self) -> bool {
        match self.process.as_ref() {
            Some(tree) => tree.has_alive_processes(),
            None => self.writer_tx.is_some(),
        }
    }

    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn pending_server_request_count(&self) -> usize {
        self.pending_server_requests
            .lock()
            .map(|map| map.len())
            .unwrap_or(0)
    }

    fn send_raw_line(&self, line: String) -> Result<(), HarnessError> {
        let Some(ref tx) = self.writer_tx else {
            return Err(HarnessError::new("agy ACP 客户端已关闭"));
        };
        tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(2))
            .map_err(|err| HarnessError::new(format!("写入 agy ACP 指令失败：{err}")))
    }

    /// Sends a synchronous JSON-RPC 2.0 request and waits up to `timeout` for its response.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.request_with_id(id, method, params, timeout)
    }

    fn request_with_id(
        &self,
        id: i64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        let (resp_tx, resp_rx) = flume::bounded(1);
        {
            let mut map = self
                .pending_rpc
                .lock()
                .map_err(|_| HarnessError::new("agy pending rpc map poisoned"))?;
            map.insert(id, resp_tx);
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 agy ACP 请求失败：{err}")))?;

        if let Err(err) = self.send_raw_line(line) {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
            return Err(err);
        }

        match resp_rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(flume::RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending_rpc.lock() {
                    map.remove(&id);
                }
                Err(HarnessError::new(format!(
                    "agy ACP 请求 '{method}' (id={id}) 超时（{}ms）",
                    timeout.as_millis()
                )))
            }
            Err(flume::RecvTimeoutError::Disconnected) => {
                let stderr = self.recent_stderr();
                let suffix = if stderr.is_empty() {
                    String::new()
                } else {
                    format!(
                        " | stderr: {}",
                        crate::model::next_prompts::clean_stderr(&stderr)
                    )
                };
                Err(HarnessError::new(format!(
                    "agy ACP 连接在等待 '{method}' 响应时断开{suffix}"
                )))
            }
        }
    }

    /// Sends a JSON-RPC 2.0 notification (no `id`, expects no response).
    pub fn notify(&self, method: &str, params: Value) -> Result<(), HarnessError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 agy ACP 通知失败：{err}")))?;
        self.send_raw_line(line)
    }

    /// Executes ACP `initialize` handshake and validates `protocolVersion == 1`.
    pub fn initialize(&self) -> Result<AgyInitializeResult, HarnessError> {
        self.initialize_with_timeout(DEFAULT_INITIALIZE_TIMEOUT)
    }

    /// Executes ACP `initialize` handshake with an explicit RPC `timeout` and validates `protocolVersion == 1`.
    pub fn initialize_with_timeout(
        &self,
        timeout: Duration,
    ) -> Result<AgyInitializeResult, HarnessError> {
        let params = json!({
            "protocolVersion": AGY_ACP_PROTOCOL_VERSION,
            "clientCapabilities": {
                "elicitation": { "form": {} }
            },
            "clientInfo": {
                "name": "p4d",
                "title": "Pocket4D",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let value = self.request("initialize", params, timeout)?;
        let protocol_version = value
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if protocol_version != AGY_ACP_PROTOCOL_VERSION {
            return Err(HarnessError::new(format!(
                "不支持的 agy ACP 协议版本：{protocol_version}（期望 {AGY_ACP_PROTOCOL_VERSION}）"
            )));
        }
        let agent_info = value.get("agentInfo");
        let agent_name = agent_info.and_then(|v| str_field(v, "name"));
        let agent_version = agent_info.and_then(|v| str_field(v, "version"));
        let caps = value.get("agentCapabilities");
        let supports_load_session = caps
            .and_then(|c| {
                c.get("loadSession")
                    .or_else(|| c.get("load_session"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
            || caps
                .and_then(|c| c.get("sessionCapabilities").or_else(|| c.get("session_capabilities")))
                .and_then(|sc| sc.get("load"))
                .is_some();
        let supports_resume_session = caps
            .and_then(|c| c.get("sessionCapabilities").or_else(|| c.get("session_capabilities")))
            .and_then(|sc| sc.get("resume"))
            .is_some();
        let supports_fork_session = caps.and_then(|c| {
            if let Some(flag) = c
                .get("forkSession")
                .or_else(|| c.get("fork_session"))
                .and_then(Value::as_bool)
            {
                return Some(flag);
            }
            let fork_cap = c
                .get("sessionCapabilities")
                .or_else(|| c.get("session_capabilities"))
                .and_then(|sc| sc.get("fork"))?;
            match fork_cap {
                Value::Bool(b) => Some(*b),
                Value::Null => Some(false),
                Value::Object(_) => Some(true),
                _ => None,
            }
        });
        let supports_image_prompt = caps
            .and_then(|c| c.get("promptCapabilities").or_else(|| c.get("prompt_capabilities")))
            .and_then(|pc| pc.get("image"))
            .and_then(Value::as_bool);

        Ok(AgyInitializeResult {
            protocol_version,
            agent_name,
            agent_version,
            supports_load_session,
            supports_resume_session,
            supports_fork_session,
            supports_image_prompt,
            raw: value,
        })
    }

    /// Hard protocol guard preventing any custom system prompt injection on Agy ACP session
    /// open/load/fork RPCs (`WO-160` P0: sending `_meta.antigravity.systemPrompt` or top-level
    /// `systemPrompt` triggers 4x custom agent quota billing).
    pub fn assert_agy_open_params_free_of_custom_system_prompt(
        method: &str,
        params: &serde_json::Map<String, Value>,
    ) -> Result<(), HarnessError> {
        if params.contains_key("systemPrompt") || params.contains_key("system_prompt") {
            return Err(HarnessError::new(format!(
                "WO-160 hard guard: agy '{method}' params MUST NOT contain top-level systemPrompt"
            )));
        }
        if let Some(meta) = params.get("_meta").and_then(Value::as_object) {
            if meta.contains_key("systemPrompt") || meta.contains_key("system_prompt") {
                return Err(HarnessError::new(format!(
                    "WO-160 hard guard: agy '{method}' _meta MUST NOT contain systemPrompt"
                )));
            }
            if let Some(ag) = meta.get("antigravity").and_then(Value::as_object)
                && (ag.contains_key("systemPrompt") || ag.contains_key("system_prompt"))
            {
                return Err(HarnessError::new(format!(
                    "WO-160 hard guard: agy '{method}' _meta.antigravity MUST NOT contain systemPrompt (triggers 4x custom agent quota)"
                )));
            }
        }
        Ok(())
    }

    /// Creates a new ACP session (`session/new`) strictly without custom system prompt fields
    /// so Agy stays on default 1x agent billing (`WO-160`).
    pub fn session_new(
        &self,
        cwd: &str,
        additional_directories: &[String],
    ) -> Result<AgySessionOpenResult, HarnessError> {
        let mut params = serde_json::Map::new();
        params.insert("cwd".to_string(), Value::String(cwd.to_string()));
        params.insert("mcpServers".to_string(), Value::Array(Vec::new()));
        if !additional_directories.is_empty() {
            params.insert(
                "additionalDirectories".to_string(),
                Value::Array(
                    additional_directories
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        Self::assert_agy_open_params_free_of_custom_system_prompt("session/new", &params)?;
        let value = self.request("session/new", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let parsed = parse_session_open_result(value, None)?;
        self.record_acp_open_state(&parsed);
        Ok(parsed)
    }

    /// Cold-resumes an existing ACP session (`session/load`) using its persisted `session_id`
    /// strictly without custom system prompt fields (`WO-160`).
    pub fn session_load(
        &self,
        session_id: &str,
        cwd: &str,
        additional_directories: &[String],
    ) -> Result<AgySessionOpenResult, HarnessError> {
        let trimmed_sid = session_id.trim();
        if trimmed_sid.is_empty() {
            return Err(HarnessError::new("session/load 需要非空的 sessionId"));
        }
        let mut params = serde_json::Map::new();
        params.insert(
            "sessionId".to_string(),
            Value::String(trimmed_sid.to_string()),
        );
        params.insert("cwd".to_string(), Value::String(cwd.to_string()));
        params.insert("mcpServers".to_string(), Value::Array(Vec::new()));
        if !additional_directories.is_empty() {
            params.insert(
                "additionalDirectories".to_string(),
                Value::Array(
                    additional_directories
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        Self::assert_agy_open_params_free_of_custom_system_prompt("session/load", &params)?;
        let (value, retained_events) =
            self.request_session_load(Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        let mut parsed = parse_session_open_result(value, Some(trimmed_sid))?;
        parsed.retained_events = retained_events;
        self.record_acp_open_state(&parsed);
        Ok(parsed)
    }

    /// Forks an existing ACP session (`session/fork`, `V3-19`), optionally branching at a persisted
    /// native `messageId` strictly without custom system prompt fields (`WO-160`).
    pub fn session_fork(
        &self,
        session_id: &str,
        cwd: &str,
        message_id: Option<&str>,
        additional_directories: &[String],
    ) -> Result<AgySessionOpenResult, HarnessError> {
        let trimmed_sid = session_id.trim();
        if trimmed_sid.is_empty() {
            return Err(HarnessError::new("session/fork 需要非空的 sessionId"));
        }
        let mut params = serde_json::Map::new();
        params.insert(
            "sessionId".to_string(),
            Value::String(trimmed_sid.to_string()),
        );
        params.insert("cwd".to_string(), Value::String(cwd.to_string()));
        params.insert("mcpServers".to_string(), Value::Array(Vec::new()));
        if let Some(msg_id) = message_id.map(str::trim).filter(|s| !s.is_empty()) {
            params.insert("messageId".to_string(), Value::String(msg_id.to_string()));
        }
        if !additional_directories.is_empty() {
            params.insert(
                "additionalDirectories".to_string(),
                Value::Array(
                    additional_directories
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        Self::assert_agy_open_params_free_of_custom_system_prompt("session/fork", &params)?;
        let value = self.request("session/fork", Value::Object(params), DEFAULT_RPC_TIMEOUT)?;
        parse_session_open_result(value, None)
    }

    /// Sends `session/load` while concurrently consuming `self.event_rx` so unbounded replay
    /// bursts (> `DEFAULT_EVENT_QUEUE_CAPACITY`) never stall the reader thread or drop
    /// interleaved control/interaction events.
    fn request_session_load(
        &self,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Vec<AgyEvent>), HarnessError> {
        enum LoadWaitItem {
            Response(Result<Result<Value, HarnessError>, flume::RecvError>),
            Event(Result<Box<AgyEvent>, flume::RecvError>),
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = flume::bounded(1);
        {
            let mut map = self
                .pending_rpc
                .lock()
                .map_err(|_| HarnessError::new("agy pending rpc map poisoned"))?;
            map.insert(id, resp_tx);
        }

        let (load_event_tx, load_event_rx) =
            flume::bounded::<AgyEvent>(DEFAULT_EVENT_QUEUE_CAPACITY);
        {
            let mut slot = self
                .active_session_load_events
                .lock()
                .map_err(|_| HarnessError::new("agy active session load events lock poisoned"))?;
            *slot = Some((id, load_event_tx));
        }
        self.active_session_load_rpc_id.store(id, Ordering::Release);
        let _load_guard = ActiveSessionLoadGuard {
            slot: &self.active_session_load_rpc_id,
            events_slot: &self.active_session_load_events,
            rpc_id: id,
        };

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/load",
            "params": params,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 agy ACP 请求失败：{err}")))?;

        if let Err(err) = self.send_raw_line(line) {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
            return Err(err);
        }

        let disconnect_err = || {
            let stderr = self.recent_stderr();
            let suffix = if stderr.is_empty() {
                String::new()
            } else {
                format!(
                    " | stderr: {}",
                    crate::model::next_prompts::clean_stderr(&stderr)
                )
            };
            HarnessError::new(format!(
                "agy ACP 连接在等待 'session/load' 响应时断开{suffix}"
            ))
        };

        let deadline = Instant::now() + timeout;
        let mut retained_events = Vec::new();
        let response_result = loop {
            let now = Instant::now();
            if now >= deadline {
                if let Ok(mut map) = self.pending_rpc.lock() {
                    map.remove(&id);
                }
                return Err(HarnessError::new(format!(
                    "agy ACP 请求 'session/load' (id={id}) 超时（{}ms）",
                    timeout.as_millis()
                )));
            }
            let remaining = deadline.saturating_duration_since(now);
            match flume::Selector::new()
                .recv(&resp_rx, LoadWaitItem::Response)
                .recv(&load_event_rx, |res| LoadWaitItem::Event(res.map(Box::new)))
                .wait_timeout(remaining)
            {
                Ok(LoadWaitItem::Response(Ok(res))) => break res,
                Ok(LoadWaitItem::Response(Err(_))) => return Err(disconnect_err()),
                Ok(LoadWaitItem::Event(Ok(ev))) => {
                    if !ev.is_session_load_replay_frame() {
                        retained_events.push(*ev);
                    }
                }
                Ok(LoadWaitItem::Event(Err(_))) => match resp_rx.recv_timeout(remaining) {
                    Ok(res) => break res,
                    Err(flume::RecvTimeoutError::Timeout) => {
                        if let Ok(mut map) = self.pending_rpc.lock() {
                            map.remove(&id);
                        }
                        return Err(HarnessError::new(format!(
                            "agy ACP 请求 'session/load' (id={id}) 超时（{}ms）",
                            timeout.as_millis()
                        )));
                    }
                    Err(flume::RecvTimeoutError::Disconnected) => return Err(disconnect_err()),
                },
                Err(flume::select::SelectError::Timeout) => {
                    if let Ok(mut map) = self.pending_rpc.lock() {
                        map.remove(&id);
                    }
                    return Err(HarnessError::new(format!(
                        "agy ACP 请求 'session/load' (id={id}) 超时（{}ms）",
                        timeout.as_millis()
                    )));
                }
            }
        };

        let value = response_result?;
        // P1-R15-01: Flush ONLY pre-response events buffered on `load_event_rx` strictly before
        // the formal `session/load` JSON-RPC response arrived (the reader thread already dropped
        // `load_event_tx` before waking `resp_tx`). Post-response notifications stay untouched in
        // `self.event_rx` and are processed as normal real-time events.
        while let Ok(ev) = load_event_rx.try_recv() {
            if !ev.is_session_load_replay_frame() {
                retained_events.push(ev);
            }
        }
        Ok((value, retained_events))
    }

    /// Dispatches an ACP `session/prompt` request asynchronously without blocking the caller.
    ///
    /// May be called concurrently while another `session/prompt` is in flight to perform
    /// mid-turn steering (`M3-01`). When the server responds to this request ID, [`AgyEvent::PromptCompleted`]
    /// is emitted on `event_receiver()`.
    pub fn session_prompt_async(&self, session_id: &str, text: &str) -> Result<i64, HarnessError> {
        self.session_prompt_with_images_async(session_id, text, &[])
    }

    /// Dispatches an ACP `session/prompt` request asynchronously carrying optional text and
    /// ACP `image` content blocks (`V3-14`).
    pub fn session_prompt_with_images_async(
        &self,
        session_id: &str,
        text: &str,
        images: &[AgyImageBlock],
    ) -> Result<i64, HarnessError> {
        let prompt_blocks = build_agy_prompt_blocks(text, images)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self
                .in_flight_prompts
                .lock()
                .map_err(|_| HarnessError::new("agy in_flight_prompts map poisoned"))?;
            map.insert(id, session_id.to_string());
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": prompt_blocks,
            }
        });
        let line = serde_json::to_string(&payload)
            .map_err(|err| HarnessError::new(format!("序列化 session/prompt 失败：{err}")))?;

        if let Err(err) = self.send_raw_line(line) {
            if let Ok(mut map) = self.in_flight_prompts.lock() {
                map.remove(&id);
            }
            return Err(err);
        }
        Ok(id)
    }

    /// Sends the ACP `session/cancel` JSON-RPC notification to abort the active prompt turn.
    pub fn session_cancel(&self, session_id: &str) -> Result<(), HarnessError> {
        self.notify("session/cancel", json!({ "sessionId": session_id }))
    }

    /// Best-effort closes/archives an active ACP session (`session/close`, `WO-007`).
    ///
    /// Uses a short 2-second timeout so runtimes that do not implement `session/close` degrade
    /// immediately without blocking local archiving.
    pub fn session_close(&self, session_id: &str) -> Result<(), HarnessError> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return Err(HarnessError::new("session/close 需要非空的 sessionId"));
        }
        let _ = self.request(
            "session/close",
            json!({ "sessionId": sid }),
            Duration::from_secs(2),
        )?;
        Ok(())
    }

    /// Returns `true` when [`Self::session_set_mode`] for `mode_id` will actually dispatch a live
    /// ACP RPC (`session/set_mode` or its non-Agy `session/set_config_option` fallback), and
    /// `false` for no-op / rejected paths such as the Agy `--dangerously-skip-permissions`
    /// launch-arg mode when the adapter does not advertise a native skip mode ID (`P1-R17-01`).
    pub fn will_send_rpc_for_session_set_mode(&self, mode_id: &str) -> bool {
        if AgyModeOption::is_dangerously_skip_permissions_mode_id(mode_id) {
            self.harness.is_agy_native() && self.resolve_native_skip_permissions_mode_id().is_some()
        } else {
            true
        }
    }

    /// Switches the active ACP session mode (`session/set_mode`).
    ///
    /// When `mode_id` selects the local `--dangerously-skip-permissions` launch mode (`WO-002`)
    /// and the running ACP server does not advertise that mode ID in `availableModes`, skips
    /// sending a `session/set_mode` RPC so ACP does not reject it with `-32602`.
    pub fn session_set_mode(
        &self,
        session_id: &str,
        mode_id: &str,
    ) -> Result<AgySetModeOutcome, HarnessError> {
        let effective_mode = if AgyModeOption::is_dangerously_skip_permissions_mode_id(mode_id) {
            if !self.harness.is_agy_native() {
                return Err(HarnessError::new(format!(
                    "{} 不支持 agy 专属跳过权限模式（dangerously-skip-permissions）",
                    self.harness.label()
                )));
            }
            if let Some(native_id) = self.resolve_native_skip_permissions_mode_id() {
                native_id
            } else {
                if self.writer_tx.is_none() {
                    return Err(HarnessError::new("agy ACP 客户端已关闭"));
                }
                return Ok(AgySetModeOutcome {
                    used_config_option_fallback: false,
                });
            }
        } else {
            mode_id.trim().to_string()
        };
        let rpc_res = self.request(
            "session/set_mode",
            json!({
                "sessionId": session_id,
                "modeId": effective_mode,
            }),
            DEFAULT_RPC_TIMEOUT,
        );
        let mut used_config_option_fallback = false;
        if let Err(err) = rpc_res {
            if !self.harness.is_agy_native()
                && matches!(err.rpc_code, Some(JSONRPC_METHOD_NOT_FOUND | -32602))
            {
                let updated = self.session_set_config_option(session_id, "mode", &effective_mode)?;
                used_config_option_fallback = true;
                if let Some(mode_opt) = updated
                    .iter()
                    .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
                    && !mode_opt.current_value.trim().is_empty()
                    && !mode_opt
                        .current_value
                        .trim()
                        .eq_ignore_ascii_case(&effective_mode)
                {
                    return Err(HarnessError::new(format!(
                        "{} ACP 未确认将模式切换到 '{effective_mode}'（实际当前模式：'{}'）",
                        self.harness.label(),
                        mode_opt.current_value.trim()
                    )));
                }
            } else {
                return Err(err);
            }
        }
        self.set_acp_reported_mode(Some(&effective_mode));
        Ok(AgySetModeOutcome {
            used_config_option_fallback,
        })
    }

    /// Updates an ACP session configuration option (`session/set_config_option`) and returns
    /// the full refreshed `configOptions` list reported by the agent.
    pub fn session_set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<Vec<AgyConfigOption>, HarnessError> {
        let res = self.request(
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            }),
            DEFAULT_RPC_TIMEOUT,
        )?;
        let updated = parse_config_options(res.get("configOptions"));
        if let Some(mode_opt) = updated
            .iter()
            .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
            && !mode_opt.current_value.trim().is_empty()
        {
            self.set_acp_reported_mode(Some(&mode_opt.current_value));
        }
        if let Some(model_opt) = updated
            .iter()
            .find(|opt| opt.category.as_deref() == Some("model") || opt.id == "model")
            && !model_opt.current_value.trim().is_empty()
        {
            self.set_acp_reported_model(Some(&model_opt.current_value));
        }
        Ok(updated)
    }

    /// Atomically consumes `request_key` and writes its JSON-RPC 2.0 response strictly once.
    ///
    /// Returns `Ok(true)` if the reply was written, or `Ok(false)` if already answered/cancelled.
    pub fn reply_server_request(
        &self,
        request_key: &str,
        response: ServerRequestResponse,
    ) -> Result<bool, HarnessError> {
        let Some(slot) = self
            .pending_server_requests
            .lock()
            .map_err(|_| HarnessError::new("agy pending_server_requests lock poisoned"))?
            .remove(request_key)
        else {
            return Ok(false);
        };
        let encoded = encode_server_request_reply(&slot.raw_id, response)?;
        self.send_raw_line(encoded)?;
        Ok(true)
    }

    /// Atomically drains every outstanding bidirectional request (`session/request_permission`
    /// and `elicitation/create`) and writes its protocol-valid cancellation reply strictly once.
    pub fn cancel_all_pending_server_requests(&self) -> Vec<String> {
        let drained: Vec<(String, PendingAgyServerRequestSlot)> = {
            let Ok(mut map) = self.pending_server_requests.lock() else {
                return Vec::new();
            };
            map.drain().collect()
        };
        let mut cancelled_keys = Vec::with_capacity(drained.len());
        for (key, slot) in drained {
            if let Ok(line) = encode_server_request_reply(&slot.raw_id, slot.cancel_response) {
                let _ = self.send_raw_line(line);
            }
            cancelled_keys.push(key);
        }
        cancelled_keys
    }

    /// Clears all pending bidirectional request slots without writing (used on disconnect).
    pub fn clear_pending_server_requests(&self) {
        if let Ok(mut map) = self.pending_server_requests.lock() {
            map.clear();
        }
    }

    /// Gracefully closes stdin (allowing `agy acp --stdio` to exit cleanly), falls back to
    /// Windows Job Object termination if needed, verifies zero surviving PIDs, and joins all
    /// stdio threads without risking writer join deadlock.
    pub fn shutdown(&mut self, timeout: Duration) -> Result<(), HarnessError> {
        let (_, res) = self.shutdown_inner(timeout, false);
        res
    }

    /// Gracefully shuts down the client, joins the reader thread completely so zero new frames
    /// can ever be pushed into `event_rx`, suppresses shutdown-induced `TransportClosed` emission,
    /// and returns every remaining buffered event in strict FIFO order (`P1-R11-03`).
    pub fn shutdown_and_join_reader(
        &mut self,
        timeout: Duration,
    ) -> (Vec<AgyEvent>, Result<(), HarnessError>) {
        self.suppress_transport_closed
            .store(true, Ordering::Release);
        self.shutdown_inner(timeout, true)
    }

    fn shutdown_inner(
        &mut self,
        timeout: Duration,
        drain_reader_events: bool,
    ) -> (Vec<AgyEvent>, Result<(), HarnessError>) {
        if !drain_reader_events {
            drop(self.stop_reader.take());
        }
        let _ = self.cancel_all_pending_server_requests();
        if let Some(tx) = self.writer_tx.take() {
            let _ = tx.send_timeout(WriterCommand::Shutdown, Duration::from_millis(50));
            drop(tx);
        }

        let writer_grace = timeout.min(Duration::from_millis(150));
        let writer_deadline = Instant::now() + writer_grace;
        let mut writer_finished = self
            .writer_thread
            .as_ref()
            .is_none_or(JoinHandle::is_finished);
        while !writer_finished && Instant::now() < writer_deadline {
            thread::sleep(Duration::from_millis(5));
            writer_finished = self
                .writer_thread
                .as_ref()
                .is_none_or(JoinHandle::is_finished);
        }

        let mut proc_err: Option<HarnessError> = None;
        if let Some(ref mut tree) = self.process {
            let res = if writer_finished {
                let grace = timeout.min(Duration::from_millis(800));
                tree.shutdown_gracefully_or_terminate(grace, timeout)
            } else {
                tree.terminate_and_wait(timeout)
            };
            if let Err(err) = res {
                proc_err = Some(HarnessError::new(format!(
                    "关闭 agy ACP 进程树失败：{err}"
                )));
            }
        }

        if let Some(handle) = self.writer_thread.take() {
            let _ = handle.join();
        }
        let mut drained = Vec::new();
        if drain_reader_events {
            // Drain continuously while waiting for the reader thread to exit so a burst of
            // last-window frames can never fill the bounded channel and stall the reader thread.
            let reader_deadline = Instant::now() + timeout;
            loop {
                while let Ok(ev) = self.event_rx.try_recv() {
                    drained.push(ev);
                }
                if self
                    .reader_thread
                    .as_ref()
                    .is_none_or(JoinHandle::is_finished)
                {
                    break;
                }
                if Instant::now() >= reader_deadline {
                    drop(self.stop_reader.take());
                    break;
                }
                match self.event_rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(ev) => drained.push(ev),
                    Err(flume::RecvTimeoutError::Timeout) => {}
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                }
            }
            if let Some(handle) = self.reader_thread.take() {
                let _ = handle.join();
            }
            // Reader thread is now 100% exited and `event_tx` is dropped; drain every remaining
            // buffered event in FIFO order.
            while let Ok(ev) = self.event_rx.try_recv() {
                drained.push(ev);
            }
            drop(self.stop_reader.take());
        } else if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }

        let res = match proc_err {
            Some(err) => Err(err),
            None => Ok(()),
        };
        (drained, res)
    }
}

impl Drop for AgyClient {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(2));
    }
}

/// Normalizes `agy` launch environment variables (`A-03` / P1-6):
/// - Always ensures `AGY_CLI_DISABLE_AUTO_UPDATE=true` unless already explicitly set under
///   the canonical uppercase key.
/// - When `case_insensitive` is `true` (Windows), removes alternate-case variants of
///   `AGY_CLI_DISABLE_AUTO_UPDATE` so they cannot shadow the canonical key, and deduplicates
///   same-name case-variant entries (last-write-wins).
pub(crate) fn normalize_agy_launch_env(
    raw_env: &[(String, String)],
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(raw_env.len() + 1);
    for (k, v) in raw_env {
        if case_insensitive
            && k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
            && k != AGY_CLI_DISABLE_AUTO_UPDATE_ENV
        {
            continue;
        }
        if case_insensitive {
            out.retain(|(existing_k, _)| !existing_k.eq_ignore_ascii_case(k));
        } else {
            out.retain(|(existing_k, _)| existing_k != k);
        }
        out.push((k.clone(), v.clone()));
    }
    if !out
        .iter()
        .any(|(k, _)| k == AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
    {
        out.push((
            AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
            "true".to_string(),
        ));
    }
    out
}

#[cfg(any(windows, test))]
fn apply_windows_case_variant_dedup<I>(
    cmd: &mut Command,
    normalized_env: &[(String, String)],
    inherited: I,
) where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    let inherited_vec: Vec<(std::ffi::OsString, std::ffi::OsString)> =
        inherited.into_iter().collect();
    let has_case_collision = inherited_vec.iter().any(|(inherited_k, _)| {
        let inherited_str = inherited_k.to_string_lossy();
        normalized_env.iter().any(|(target_k, _)| {
            inherited_str.eq_ignore_ascii_case(target_k) && inherited_str.as_ref() != target_k
        })
    });
    if !has_case_collision {
        return;
    }
    cmd.env_clear();
    for (inherited_k, inherited_v) in inherited_vec {
        if crate::harness::is_foreign_host_env_key(&inherited_k) {
            continue;
        }
        let inherited_str = inherited_k.to_string_lossy();
        let collides = normalized_env
            .iter()
            .any(|(target_k, _)| inherited_str.eq_ignore_ascii_case(target_k));
        if !collides {
            cmd.env(inherited_k, inherited_v);
        }
    }
}

pub(crate) fn normalize_acp_launch_env(
    raw_env: &[(String, String)],
    case_insensitive: bool,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::with_capacity(raw_env.len());
    for (k, v) in raw_env {
        if case_insensitive {
            out.retain(|(existing_k, _)| !existing_k.eq_ignore_ascii_case(k));
        } else {
            out.retain(|(existing_k, _)| existing_k != k);
        }
        out.push((k.clone(), v.clone()));
    }
    out
}

pub(crate) fn build_spawn_command(config: &AgyLaunchConfig) -> Command {
    let mut cmd = {
        #[cfg(windows)]
        {
            let ext = config
                .program
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            if matches!(ext.as_deref(), Some("cmd" | "bat")) {
                let mut cmd = Command::new("cmd.exe");
                cmd.arg("/d")
                    .arg("/v:off")
                    .arg("/c")
                    .arg(&config.program)
                    .args(&config.args);
                cmd
            } else {
                let mut cmd = Command::new(&config.program);
                cmd.args(&config.args);
                cmd
            }
        }
        #[cfg(not(windows))]
        {
            let mut cmd = Command::new(&config.program);
            cmd.args(&config.args);
            cmd
        }
    };
    if let Some(ref cwd) = config.cwd {
        cmd.current_dir(cwd);
    }
    let normalized_env = if config.harness.is_agy_native() {
        normalize_agy_launch_env(&config.env, cfg!(windows))
    } else {
        normalize_acp_launch_env(&config.env, cfg!(windows))
    };
    #[cfg(windows)]
    apply_windows_case_variant_dedup(&mut cmd, &normalized_env, std::env::vars_os());
    apply_sanitized_harness_env(&mut cmd, &normalized_env);
    cmd
}

fn encode_server_request_reply(
    request_id: &Value,
    reply: ServerRequestResponse,
) -> Result<String, HarnessError> {
    let wire = match reply {
        ServerRequestResponse::Result(result) => json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": result,
        }),
        ServerRequestResponse::Error {
            code,
            message,
            data,
        } => {
            let mut err_obj = serde_json::Map::new();
            err_obj.insert("code".to_string(), Value::from(code));
            err_obj.insert("message".to_string(), Value::String(message));
            if let Some(d) = data {
                err_obj.insert("data".to_string(), d);
            }
            json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": Value::Object(err_obj),
            })
        }
    };
    serde_json::to_string(&wire)
        .map_err(|err| HarnessError::new(format!("序列化 agy ACP 双向响应失败：{err}")))
}

impl super::ReaderEvent for AgyEvent {
    fn can_drop_on_timeout(&self) -> bool {
        matches!(
            self,
            Self::SessionUpdate {
                update: AgySessionUpdate::AgentText { .. } | AgySessionUpdate::AgentThought { .. },
                ..
            }
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn run_reader_loop<R: Read>(
    reader: R,
    pending_rpc: PendingRpcMap,
    in_flight_prompts: InFlightPromptMap,
    pending_server_requests: PendingServerRequestMap,
    active_session_load_rpc_id: Arc<AtomicI64>,
    active_session_load_events: ActiveSessionLoadEvents,
    suppress_config_updates: Arc<AtomicUsize>,
    suppress_mode_updates: Arc<AtomicUsize>,
    suppress_transport_closed: Arc<std::sync::atomic::AtomicBool>,
    writer_tx: Sender<WriterCommand>,
    event_tx: super::ReaderEvents<AgyEvent>,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    normalize_opencode_raw_output: bool,
) {
    let mut br = BufReader::new(reader);
    let mut line = String::new();
    let close_reason = loop {
        line.clear();
        if line.capacity() > 256 * 1024 {
            line = String::new();
        }
        match br.read_line(&mut line) {
            Ok(0) => break "agy ACP stdio 通道已关闭（EOF）".to_string(),
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                handle_inbound_frame(
                    value,
                    &pending_rpc,
                    &in_flight_prompts,
                    &pending_server_requests,
                    &active_session_load_rpc_id,
                    &active_session_load_events,
                    &suppress_config_updates,
                    &suppress_mode_updates,
                    &writer_tx,
                    &event_tx,
                    normalize_opencode_raw_output,
                );
            }
            Err(err) => break format!("读取 agy ACP stdout 失败：{err}"),
        }
    };

    active_session_load_rpc_id.store(0, Ordering::Release);
    if let Ok(mut slot) = active_session_load_events.lock() {
        *slot = None;
    }
    if let Ok(mut map) = pending_rpc.lock() {
        map.clear();
    }
    if let Ok(mut map) = in_flight_prompts.lock() {
        map.clear();
    }
    if let Ok(mut map) = pending_server_requests.lock() {
        map.clear();
    }
    if !suppress_transport_closed.load(Ordering::Acquire) {
        let recent_stderr = stderr_lines
            .lock()
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        event_tx.send(AgyEvent::TransportClosed {
            reason: close_reason,
            recent_stderr,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_inbound_frame(
    value: Value,
    pending_rpc: &PendingRpcMap,
    in_flight_prompts: &InFlightPromptMap,
    pending_server_requests: &PendingServerRequestMap,
    active_session_load_rpc_id: &AtomicI64,
    active_session_load_events: &ActiveSessionLoadEvents,
    suppress_config_updates: &AtomicUsize,
    suppress_mode_updates: &AtomicUsize,
    writer_tx: &Sender<WriterCommand>,
    event_tx: &super::ReaderEvents<AgyEvent>,
    normalize_opencode_raw_output: bool,
) {
    let Some(obj) = value.as_object() else {
        return;
    };
    let send_event = |ev: AgyEvent| {
        if active_session_load_rpc_id.load(Ordering::Acquire) != 0 {
            let load_tx = active_session_load_events
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|(_, tx)| tx.clone()));
            if let Some(tx) = load_tx {
                match tx.send(ev) {
                    Ok(()) => return,
                    Err(flume::SendError(ev)) => {
                        event_tx.send(ev);
                        return;
                    }
                }
            }
        }
        event_tx.send(ev);
    };
    let has_method = obj.get("method").and_then(Value::as_str);
    let has_id = obj.get("id").filter(|id| !id.is_null());

    // 1. JSON-RPC Response (id present, no method)
    if has_method.is_none()
        && let Some(raw_id) = has_id
        && let Some(id_num) = raw_id.as_i64()
    {
        let rpc_result = parse_rpc_response_result(obj);

        // Clear the session/load replay gate and detach the pre-response event channel strictly
        // BEFORE waking the RPC waiter so all subsequent live frames on stdout route directly to
        // `event_tx` and can never fold into `retained_events` (`P1-R15-01`).
        if active_session_load_rpc_id
            .compare_exchange(id_num, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
            && let Ok(mut slot) = active_session_load_events.lock()
            && slot.as_ref().is_some_and(|(load_id, _)| *load_id == id_num)
        {
            *slot = None;
        }

        // Synchronous control request response
        let sync_waiter = pending_rpc.lock().ok().and_then(|mut map| map.remove(&id_num));
        if let Some(tx) = sync_waiter {
            let _ = tx.send(rpc_result);
            return;
        }

        // Asynchronous `session/prompt` (or concurrent steer) response
        let prompt_sid = in_flight_prompts
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&id_num));
        if let Some(session_id) = prompt_sid {
            let event = match rpc_result {
                Ok(res) => {
                    let stop_reason =
                        str_field(&res, "stopReason").unwrap_or_else(|| "end_turn".to_string());
                    let usage = res.get("usage").and_then(parse_prompt_usage);
                    let message_id = str_field(&res, "messageId")
                        .or_else(|| str_field(&res, "message_id"))
                        .or_else(|| str_field(&res, "assistantMessageId"))
                        .or_else(|| str_field(&res, "userMessageId"));
                    AgyEvent::PromptCompleted {
                        request_id: id_num,
                        session_id,
                        stop_reason,
                        usage,
                        message_id,
                        error: None,
                    }
                }
                Err(err) => AgyEvent::PromptCompleted {
                    request_id: id_num,
                    session_id,
                    stop_reason: "error".to_string(),
                    usage: None,
                    message_id: None,
                    error: Some(err),
                },
            };
            send_event(event);
        }
        return;
    }

    let Some(method) = has_method else {
        return;
    };
    let params = obj.get("params").unwrap_or(&Value::Null);

    // 2. Server -> Client bidirectional JSON-RPC Request (both id and method present)
    if let Some(raw_id) = has_id {
        let normalized_method = method.strip_prefix("_antigravity/").unwrap_or(method);
        match normalized_method {
            "session/request_permission" => {
                let req = parse_permission_request(raw_id, params);
                let key = req.request_key.clone();
                if let Ok(mut map) = pending_server_requests.lock() {
                    map.insert(
                        key,
                        PendingAgyServerRequestSlot {
                            raw_id: raw_id.clone(),
                            cancel_response: AgyPermissionRequest::cancel_response(),
                        },
                    );
                }
                send_event(AgyEvent::PermissionRequested(Box::new(req)));
            }
            "elicitation/create" => {
                let req = parse_elicitation_request(raw_id, params);
                let key = req.request_key.clone();
                if let Ok(mut map) = pending_server_requests.lock() {
                    map.insert(
                        key,
                        PendingAgyServerRequestSlot {
                            raw_id: raw_id.clone(),
                            cancel_response: AgyElicitationRequest::cancel_response(),
                        },
                    );
                }
                send_event(AgyEvent::ElicitationRequested(Box::new(req)));
            }
            other => {
                let reason = format!("未知或暂未支持的 agy ACP 双向请求方法 '{other}'");
                let reply = ServerRequestResponse::Error {
                    code: JSONRPC_METHOD_NOT_FOUND,
                    message: format!("Method not found: {other}"),
                    data: Some(json!({ "method": other })),
                };
                if let Ok(line) = encode_server_request_reply(raw_id, reply) {
                    let _ = writer_tx.send_timeout(WriterCommand::Line(line), Duration::from_secs(2));
                }
                send_event(AgyEvent::ServerRequestRejected {
                    request_id: raw_id.clone(),
                    session_id: str_field(params, "sessionId"),
                    method: other.to_string(),
                    reason,
                });
            }
        }
        return;
    }

    // 3. Server -> Client Notification (`session/update`)
    if method == "session/update" {
        let session_id = str_field(params, "sessionId").unwrap_or_default();
        if let Some(raw_update) = params.get("update")
            && let Some(update) =
                parse_session_update_with_options(raw_update, normalize_opencode_raw_output)
        {
            if active_session_load_rpc_id.load(Ordering::Acquire) != 0
                && update.is_historical_replay_frame()
            {
                return;
            }
            match update {
                AgySessionUpdate::ConfigUpdate { .. }
                    if suppress_config_updates.load(Ordering::Acquire) > 0 =>
                {
                    return;
                }
                AgySessionUpdate::ModeUpdate { .. }
                    if suppress_mode_updates.load(Ordering::Acquire) > 0 =>
                {
                    return;
                }
                _ => {}
            }
            send_event(AgyEvent::SessionUpdate { session_id, update });
        }
    }
}

fn parse_rpc_response_result(obj: &serde_json::Map<String, Value>) -> Result<Value, HarnessError> {
    if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = str_field(err, "message").unwrap_or_else(|| err.to_string());
        return Err(HarnessError::rpc(
            code,
            crate::model::next_prompts::clean_diagnostic(&message),
        ));
    }
    Ok(obj.get("result").cloned().unwrap_or(Value::Null))
}

pub fn parse_session_open_result(
    value: Value,
    fallback_session_id: Option<&str>,
) -> Result<AgySessionOpenResult, HarnessError> {
    let session_id = str_field(&value, "sessionId")
        .or_else(|| fallback_session_id.map(str::to_string))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            HarnessError::new(format!("ACP session/new 响应缺少 sessionId：{value}"))
        })?;

    let config_options = parse_config_options(value.get("configOptions"));

    let models_obj = value.get("models").filter(|v| !v.is_null());
    let model_cfg_opt = config_options
        .iter()
        .find(|opt| opt.category.as_deref() == Some("model") || opt.id == "model");

    let current_model_id = models_obj
        .and_then(|m| str_field(m, "currentModelId"))
        .or_else(|| {
            model_cfg_opt
                .map(|opt| opt.current_value.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let mut available_models: Vec<AgyAvailableModel> = models_obj
        .and_then(|m| m.get("availableModels"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|entry| {
                    let model_id = str_field(entry, "modelId")?;
                    let name = str_field(entry, "name").unwrap_or_else(|| model_id.clone());
                    let supports_image = parse_agy_supports_image(entry);
                    Some(AgyAvailableModel {
                        model_id,
                        name,
                        supports_image,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if available_models.is_empty()
        && let Some(opt) = model_cfg_opt
    {
        available_models = opt
            .options
            .iter()
            .map(|choice| AgyAvailableModel {
                model_id: choice.value.clone(),
                name: if choice.name.trim().is_empty() {
                    choice.value.clone()
                } else {
                    choice.name.clone()
                },
                supports_image: choice.supports_image,
            })
            .collect();
    }

    let modes = value
        .get("modes")
        .filter(|v| !v.is_null())
        .and_then(|m| {
            let current_mode_id = str_field(m, "currentModeId");
            let available_modes: Vec<AgyModeEntry> = m
                .get("availableModes")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|entry| {
                            let id = str_field(entry, "id")?;
                            let name = str_field(entry, "name").unwrap_or_else(|| id.clone());
                            let description = str_field(entry, "description");
                            Some(AgyModeEntry {
                                id,
                                name,
                                description,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if current_mode_id.is_some() || !available_modes.is_empty() {
                Some(AgyModesState {
                    current_mode_id,
                    available_modes,
                })
            } else {
                None
            }
        })
        .or_else(|| {
            let mode_opt = config_options
                .iter()
                .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")?;
            let current_mode_id = (!mode_opt.current_value.trim().is_empty())
                .then(|| mode_opt.current_value.trim().to_string());
            let available_modes: Vec<AgyModeEntry> = mode_opt
                .options
                .iter()
                .map(|choice| AgyModeEntry {
                    id: choice.value.clone(),
                    name: if choice.name.trim().is_empty() {
                        choice.value.clone()
                    } else {
                        choice.name.clone()
                    },
                    description: choice.description.clone(),
                })
                .collect();
            if current_mode_id.is_some() || !available_modes.is_empty() {
                Some(AgyModesState {
                    current_mode_id,
                    available_modes,
                })
            } else {
                None
            }
        });

    Ok(AgySessionOpenResult {
        session_id,
        current_model_id,
        available_models,
        modes,
        config_options,
        retained_events: Vec::new(),
        raw: value,
    })
}

pub(crate) fn parse_config_options(raw: Option<&Value>) -> Vec<AgyConfigOption> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|entry| {
            let id = str_field(entry, "id")?;
            let name = str_field(entry, "name").unwrap_or_else(|| id.clone());
            let category = str_field(entry, "category");
            let option_type = str_field(entry, "type");
            let current_value = match entry.get("currentValue") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let mut options = Vec::new();
            if let Some(opts) = entry.get("options").and_then(Value::as_array) {
                for item in opts {
                    // Grouped select options: `{ group, name, options: [...] }`
                    if let Some(nested) = item.get("options").and_then(Value::as_array) {
                        for sub in nested {
                            if let Some(choice) = parse_config_choice(sub) {
                                options.push(choice);
                            }
                        }
                    } else if let Some(choice) = parse_config_choice(item) {
                        options.push(choice);
                    }
                }
            }
            Some(AgyConfigOption {
                id,
                name,
                category,
                option_type,
                current_value,
                options,
            })
        })
        .collect()
}

fn parse_config_choice(item: &Value) -> Option<AgyConfigOptionChoice> {
    let value = str_field(item, "value")?;
    let name = str_field(item, "name").unwrap_or_else(|| value.clone());
    let description = str_field(item, "description");
    let supports_image = parse_agy_supports_image(item);
    Some(AgyConfigOptionChoice {
        value,
        name,
        description,
        supports_image,
    })
}

fn parse_agy_supports_image(val: &Value) -> Option<bool> {
    if let Some(arr) = val
        .get("inputModalities")
        .or_else(|| val.get("input_modalities"))
        .or_else(|| val.get("input"))
        .and_then(Value::as_array)
        && !arr.is_empty()
    {
        return Some(arr.iter().any(|entry| {
            entry
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("image"))
        }));
    }
    for key in [
        "supportsImage",
        "supports_image",
        "supportsVision",
        "supports_vision",
    ] {
        if let Some(flag) = val.get(key).and_then(Value::as_bool) {
            return Some(flag);
        }
    }
    None
}

fn parse_prompt_usage(raw: &Value) -> Option<AgyPromptUsage> {
    if !raw.is_object() {
        return None;
    }
    let usage = AgyPromptUsage {
        input_tokens: raw.get("inputTokens").and_then(Value::as_u64),
        output_tokens: raw.get("outputTokens").and_then(Value::as_u64),
        cached_read_tokens: raw.get("cachedReadTokens").and_then(Value::as_u64),
        cached_write_tokens: raw.get("cachedWriteTokens").and_then(Value::as_u64),
        thought_tokens: raw.get("thoughtTokens").and_then(Value::as_u64),
        total_tokens: raw.get("totalTokens").and_then(Value::as_u64),
    };
    if usage == AgyPromptUsage::default() {
        None
    } else {
        Some(usage)
    }
}

/// Parses an ACP `session/update` payload into a strongly typed [`AgySessionUpdate`].
pub fn parse_session_update(raw: &Value) -> Option<AgySessionUpdate> {
    parse_session_update_with_options(raw, false)
}

/// Parses an ACP `session/update` payload, optionally normalizing OpenCode `rawOutput` fields.
pub fn parse_session_update_with_options(
    raw: &Value,
    normalize_opencode_raw_output: bool,
) -> Option<AgySessionUpdate> {
    let kind = str_field(raw, "sessionUpdate")?;
    match kind.as_str() {
        "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
            let content = raw.get("content")?;
            if str_field(content, "type").as_deref() != Some("text") {
                return None;
            }
            let text = content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let message_id = str_field(raw, "messageId")
                .or_else(|| str_field(raw, "message_id"))
                .or_else(|| str_field(content, "messageId"))
                .or_else(|| str_field(content, "message_id"));
            match kind.as_str() {
                "user_message_chunk" => Some(AgySessionUpdate::UserText { text, message_id }),
                "agent_message_chunk" => Some(AgySessionUpdate::AgentText { text, message_id }),
                _ => Some(AgySessionUpdate::AgentThought { text, message_id }),
            }
        }
        "tool_call" | "tool_call_update" => {
            let tool_call_id = str_field(raw, "toolCallId").unwrap_or_default();
            if tool_call_id.is_empty() {
                return None;
            }
            let is_start = kind == "tool_call";
            let name = str_field(raw, "name").or_else(|| {
                if is_start {
                    str_field(raw, "title").or_else(|| Some("Tool".to_string()))
                } else {
                    None
                }
            });
            let title = str_field(raw, "title");
            let tool_kind = str_field(raw, "kind");
            let status = str_field(raw, "status");
            let args = raw
                .get("args")
                .or_else(|| raw.get("rawInput"))
                .filter(|v| !v.is_null())
                .cloned();
            let mut raw_output = raw.get("rawOutput").filter(|v| !v.is_null()).cloned();
            if normalize_opencode_raw_output
                && let Some(ref mut raw_out) = raw_output
            {
                normalize_opencode_tool_raw_output(raw_out);
            }
            let content = raw
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let locations = raw
                .get("locations")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|loc| str_field(loc, "path"))
                        .collect()
                })
                .unwrap_or_default();
            let payload = AgyToolCallUpdate {
                tool_call_id,
                name,
                title,
                kind: tool_kind,
                status,
                args,
                raw_output,
                content,
                locations,
            };
            if is_start {
                Some(AgySessionUpdate::ToolCall(payload))
            } else {
                Some(AgySessionUpdate::ToolUpdate(payload))
            }
        }
        "usage_update" => {
            let used = raw.get("used").and_then(Value::as_u64)?;
            let size = raw.get("size").and_then(Value::as_u64)?;
            Some(AgySessionUpdate::UsageContext { used, size })
        }
        "config_option_update" => {
            let config_options = parse_config_options(raw.get("configOptions"));
            Some(AgySessionUpdate::ConfigUpdate { config_options })
        }
        "current_mode_update" => {
            let current_mode_id = str_field(raw, "currentModeId")?;
            Some(AgySessionUpdate::ModeUpdate { current_mode_id })
        }
        "session_info_update" => {
            let title = str_field(raw, "title");
            Some(AgySessionUpdate::SessionInfo { title })
        }
        "plan" => {
            let entries = parse_plan_entries_from_value(raw);
            Some(AgySessionUpdate::Plan { entries })
        }
        "available_commands_update" => {
            let commands = parse_available_commands_from_value(raw);
            Some(AgySessionUpdate::AvailableCommands { commands })
        }
        other => Some(AgySessionUpdate::Other {
            kind: other.to_string(),
            raw: raw.clone(),
        }),
    }
}

fn parse_available_commands_from_value(raw: &Value) -> Vec<AgySlashCommand> {
    let Some(arr) = raw
        .get("availableCommands")
        .or_else(|| raw.get("available_commands"))
        .or_else(|| raw.get("commands"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut parsed = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(name) = str_field(item, "name").or_else(|| str_field(item, "command")) else {
            continue;
        };
        let description = str_field(item, "description").unwrap_or_default();
        let input_hint = item
            .get("input")
            .and_then(|inp| str_field(inp, "hint"))
            .or_else(|| str_field(item, "inputHint"))
            .or_else(|| str_field(item, "input_hint"));
        parsed.push(AgySlashCommand::new(name, description, input_hint));
    }
    normalize_agy_slash_commands(parsed)
}

/// Returns `true` when an ACP `tool_call`/`tool_call_update` represents agy's native
/// `update_steps` checklist tool (observed on live `agy.EXE v1.5.30`, `V3-12`).
pub fn is_agy_plan_tool_call(tool: &AgyToolCallUpdate) -> bool {
    let by_name = tool
        .name
        .as_deref()
        .is_some_and(|n| compact_tool_name(n) == "updatesteps");
    if by_name {
        return true;
    }
    tool.title.as_deref().is_some_and(|t| {
        let lower = t.trim().to_ascii_lowercase();
        lower == "run update_steps" || compact_tool_name(&lower) == "updatesteps"
    })
}

/// Extracts plan entries from an `update_steps` ACP tool frame (`args.steps` / `args.entries`, `V3-12`).
pub fn extract_agy_plan_from_tool_call(tool: &AgyToolCallUpdate) -> Option<Vec<AgyPlanEntry>> {
    if !is_agy_plan_tool_call(tool) {
        return None;
    }
    let args = tool.args.as_ref()?;
    let entries = parse_plan_entries_from_value(args);
    (!entries.is_empty()).then_some(entries)
}

fn parse_plan_entries_from_value(raw: &Value) -> Vec<AgyPlanEntry> {
    if let Some(s) = raw.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return parse_plan_entries_from_value(&parsed);
    }
    let Some(arr) = raw
        .get("entries")
        .or_else(|| raw.get("steps"))
        .and_then(Value::as_array)
    else {
        for wrapper in ["input", "arguments", "params", "parameters"] {
            if let Some(inner) = raw.get(wrapper) {
                let nested = parse_plan_entries_from_value(inner);
                if !nested.is_empty() {
                    return nested;
                }
            }
        }
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let content = str_field(item, "content")
                .or_else(|| str_field(item, "title"))
                .or_else(|| str_field(item, "text"))?;
            let status = str_field(item, "status")
                .map(|s| AgyPlanStepStatus::parse_wire(&s))
                .unwrap_or(AgyPlanStepStatus::Pending);
            let priority = str_field(item, "priority");
            Some(AgyPlanEntry {
                content,
                status,
                priority,
            })
        })
        .collect()
}

fn parse_permission_request(request_id: &Value, params: &Value) -> AgyPermissionRequest {
    let session_id = str_field(params, "sessionId").unwrap_or_default();
    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
    let tool_call_id = str_field(tool_call, "toolCallId");
    let tool_title = str_field(tool_call, "title");
    let tool_name = str_field(tool_call, "name")
        .or_else(|| tool_title.clone())
        .unwrap_or_else(|| "Tool".to_string());
    let tool_kind = str_field(tool_call, "kind");
    let input = tool_call
        .get("args")
        .or_else(|| tool_call.get("rawInput"))
        .filter(|v| !v.is_null());
    let content = tool_call
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let command = extract_command_line(input);
    let cwd = extract_cwd(input);
    let diff_files = extract_acp_diff_files(&content, false, true);
    let body_text = extract_content_body_text(&content);
    let description = if let Some(ref cmd) = command {
        Some(cmd.clone())
    } else if !body_text.trim().is_empty() {
        Some(body_text.chars().take(4000).collect())
    } else {
        input.and_then(|v| {
            let s = serde_json::to_string(v).ok()?;
            (!s.is_empty() && s != "{}").then(|| s.chars().take(4000).collect())
        })
    };

    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = str_field(opt, "optionId")?;
                    let name = str_field(opt, "name").unwrap_or_else(|| option_id.clone());
                    let kind = str_field(opt, "kind").unwrap_or_else(|| "allow_once".to_string());
                    Some(AgyPermissionOption {
                        option_id,
                        name,
                        kind,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    AgyPermissionRequest {
        request_id: request_id.clone(),
        request_key: next_agy_server_request_key(),
        session_id,
        tool_call_id,
        tool_name,
        tool_title,
        tool_kind,
        command,
        cwd,
        description,
        diff_files,
        options,
    }
}

fn parse_elicitation_request(request_id: &Value, params: &Value) -> AgyElicitationRequest {
    let session_id = str_field(params, "sessionId").unwrap_or_default();
    let tool_call_id = str_field(params, "toolCallId");
    let mode = str_field(params, "mode").unwrap_or_else(|| "form".to_string());
    let message = str_field(params, "message").unwrap_or_default();
    let url = str_field(params, "url");
    let schema = params.get("requestedSchema").unwrap_or(&Value::Null);
    let title = str_field(schema, "title")
        .or_else(|| (!message.trim().is_empty()).then(|| message.clone()))
        .unwrap_or_else(|| "agy 结构化提问".to_string());

    let required_set: Vec<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut fields = Vec::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (key, prop) in props {
            if let Some(base) = key.strip_suffix("_other")
                && props.contains_key(base)
            {
                continue;
            }
            let multi_select = str_field(prop, "type").as_deref() == Some("array");
            let choices_container = if multi_select {
                prop.get("items").unwrap_or(&Value::Null)
            } else {
                prop
            };
            let variants = choices_container
                .get("oneOf")
                .or_else(|| choices_container.get("anyOf"))
                .or_else(|| choices_container.get("enum"))
                .and_then(Value::as_array);
            let options: Vec<AgyElicitationOption> = variants
                .map(|arr| {
                    arr.iter()
                        .filter_map(|variant| {
                            if let Some(s) = variant.as_str() {
                                return Some(AgyElicitationOption {
                                    const_value: s.to_string(),
                                    label: s.to_string(),
                                    description: None,
                                });
                            }
                            let const_val = str_field(variant, "const")
                                .or_else(|| str_field(variant, "value"))?;
                            let label =
                                str_field(variant, "title").unwrap_or_else(|| const_val.clone());
                            let description = str_field(variant, "description");
                            Some(AgyElicitationOption {
                                const_value: const_val,
                                label,
                                description,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let other_key_name = format!("{key}_other");
            let other_key = props.contains_key(&other_key_name).then_some(other_key_name);
            let prompt = str_field(prop, "title")
                .or_else(|| str_field(prop, "description"))
                .or_else(|| (!message.trim().is_empty()).then(|| message.clone()))
                .unwrap_or_else(|| key.clone());
            let is_secret = str_field(prop, "format").as_deref() == Some("password");
            let optional = !required_set.iter().any(|r| r == key);

            fields.push(AgyElicitationField {
                key: key.clone(),
                other_key,
                prompt,
                multi_select,
                is_secret,
                optional,
                options,
            });
        }
    }

    AgyElicitationRequest {
        request_id: request_id.clone(),
        request_key: next_agy_server_request_key(),
        session_id,
        tool_call_id,
        mode,
        title,
        message,
        url,
        fields,
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn compact_tool_name(name: &str) -> String {
    let base = name
        .rsplit_once(':')
        .map(|(_, r)| r)
        .or_else(|| name.rsplit_once('.').map(|(_, r)| r))
        .unwrap_or(name);
    base.chars()
        .filter(|c| *c != '_' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_command_tool_name(compact: &str) -> bool {
    matches!(
        compact,
        "runcommand" | "bash" | "exec" | "terminal" | "run" | "shell" | "powershell" | "command"
    )
}

fn is_file_mutating_tool_name(compact: &str) -> bool {
    matches!(
        compact,
        "writetofile"
            | "writefile"
            | "write"
            | "replacefilecontent"
            | "multireplacefilecontent"
            | "replacecontent"
            | "replace"
            | "editfile"
            | "edit"
            | "sedfile"
            | "patch"
    )
}

fn is_read_tool_name(compact: &str) -> bool {
    matches!(
        compact,
        "readfile"
            | "read"
            | "viewfile"
            | "grepsearch"
            | "grep"
            | "findbyname"
            | "find"
            | "listdir"
            | "ls"
            | "glob"
    )
}

fn extract_nested_str(value: Option<&Value>, keys: &[&str], depth: u8) -> Option<String> {
    if depth > 6 {
        return None;
    }
    let val = value?;
    if let Some(s) = val.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
    {
        return extract_nested_str(Some(&parsed), keys, depth + 1);
    }
    let obj = val.as_object()?;
    for key in keys {
        if let Some(s) = obj
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    for wrapper in ["input", "arguments", "params", "parameters"] {
        if let Some(inner) = obj.get(wrapper)
            && let Some(found) = extract_nested_str(Some(inner), keys, depth + 1)
        {
            return Some(found);
        }
    }
    None
}

fn extract_command_line(args: Option<&Value>) -> Option<String> {
    extract_nested_str(
        args,
        &[
            "CommandLine",
            "commandLine",
            "command_line",
            "command",
            "cmd",
            "script",
        ],
        0,
    )
}

fn extract_cwd(args: Option<&Value>) -> Option<String> {
    extract_nested_str(args, &["Cwd", "cwd", "workingDirectory", "working_directory"], 0)
}

fn extract_target_path(args: Option<&Value>) -> Option<String> {
    extract_nested_str(
        args,
        &[
            "TargetFile",
            "targetFile",
            "target_file",
            "AbsolutePath",
            "absolutePath",
            "absolute_path",
            "Path",
            "path",
            "filePath",
            "file_path",
            "file",
        ],
        0,
    )
}

fn extract_content_body_text(content: &[Value]) -> String {
    let mut parts = Vec::new();
    for entry in content {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let block = if obj.get("type").and_then(Value::as_str) == Some("content") {
            obj.get("content").and_then(Value::as_object)
        } else {
            Some(obj)
        };
        if let Some(text) = block
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            parts.push(text.to_string());
        }
    }
    parts.join("\n")
}

pub(crate) fn extract_tool_output_text(raw_output: Option<&Value>, content: &[Value]) -> String {
    if let Some(raw) = raw_output {
        if let Some(s) = raw.as_str() {
            return s.to_string();
        }
        if let Some(obj) = raw.as_object()
            && let Some(stdout) = obj.get("stdout").and_then(Value::as_str)
        {
            let stderr = obj.get("stderr").and_then(Value::as_str).unwrap_or("");
            if stderr.is_empty() {
                return stdout.to_string();
            }
            if stdout.is_empty() {
                return stderr.to_string();
            }
            return format!("{stdout}\n{stderr}");
        }
        if !raw.is_null() {
            return serde_json::to_string_pretty(raw).unwrap_or_default();
        }
    }
    extract_content_body_text(content)
}

fn extract_acp_diff_files(
    content: &[Value],
    confirmed: bool,
    diff_null_old_text_is_new_file: bool,
) -> Vec<UnifiedDiffFile> {
    let mut out = Vec::new();
    for entry in content {
        if str_field(entry, "type").as_deref() != Some("diff") {
            continue;
        }
        let Some(path) = str_field(entry, "path") else {
            continue;
        };
        if let Some(raw_diff) = str_field(entry, "diff") {
            out.push(UnifiedDiffFile::from_unified_diff(path, &raw_diff, confirmed));
            continue;
        }
        let old_text = entry.get("oldText").and_then(Value::as_str);
        let new_text = entry.get("newText").and_then(Value::as_str);
        match (old_text, new_text) {
            (None, Some(new)) if diff_null_old_text_is_new_file => {
                out.push(UnifiedDiffFile::from_whole_file_change(path, new, true, confirmed));
            }
            (None, Some(_)) => {}
            (Some(old), None) => {
                out.push(UnifiedDiffFile::from_whole_file_change(path, old, false, confirmed));
            }
            (Some(old), Some(new)) => {
                let unified = build_unified_diff(old, new);
                if !unified.is_empty() {
                    out.push(UnifiedDiffFile::from_unified_diff(path, &unified, confirmed));
                }
            }
            (None, None) => {}
        }
    }
    out
}

const UNIFIED_DIFF_CONTEXT_LINES: usize = 3;
/// Caps Myers O(ND) search depth so pathological full-file rewrites degrade safely
/// without unbounded trace memory allocation (`WO-011`).
const MYERS_MAX_EDIT_DISTANCE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineDiffOp {
    Equal,
    Delete,
    Insert,
}

enum DiffEntry<'a> {
    Equal {
        old_idx: usize,
        new_idx: usize,
        text: &'a str,
    },
    Delete {
        old_idx: usize,
        text: &'a str,
    },
    Insert {
        new_idx: usize,
        text: &'a str,
    },
}

fn normalize_diff_newlines(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\r') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Computes a shortest line-level edit script via Myers O(ND) algorithm with a bounded
/// edit-distance guard (`MYERS_MAX_EDIT_DISTANCE`).
fn compute_myers_line_ops(old_lines: &[&str], new_lines: &[&str]) -> Vec<LineDiffOp> {
    let n = old_lines.len();
    let m = new_lines.len();
    if n == 0 {
        return vec![LineDiffOp::Insert; m];
    }
    if m == 0 {
        return vec![LineDiffOp::Delete; n];
    }

    let max_d = (n + m).min(MYERS_MAX_EDIT_DISTANCE);
    let offset = max_d as isize;
    let mut v = vec![0usize; 2 * max_d + 1];
    // Compact trace: for each edit depth `d`, stores only the `d + 1` active diagonals
    // `k = -d, -d + 2, ..., d` so trace memory stays O(D^2) for the actual edit distance D.
    let mut trace: Vec<Vec<usize>> = Vec::new();
    let mut found_d: Option<usize> = None;

    for d in 0..=max_d {
        let d_isize = d as isize;
        let mut hit = false;
        let mut k = -d_isize;
        while k <= d_isize {
            let mut x = if d == 0 {
                0
            } else if k == -d_isize
                || (k != d_isize
                    && v[(offset + k - 1) as usize] < v[(offset + k + 1) as usize])
            {
                v[(offset + k + 1) as usize]
            } else {
                v[(offset + k - 1) as usize] + 1
            };
            let mut y = (x as isize - k) as usize;
            while x < n && y < m && old_lines[x] == new_lines[y] {
                x += 1;
                y += 1;
            }
            v[(offset + k) as usize] = x;
            if x == n && y == m {
                hit = true;
                break;
            }
            k += 2;
        }

        if hit {
            found_d = Some(d);
            break;
        }

        let mut snapshot = Vec::with_capacity(d + 1);
        let mut sk = -d_isize;
        while sk <= d_isize {
            snapshot.push(v[(offset + sk) as usize]);
            sk += 2;
        }
        trace.push(snapshot);
    }

    let Some(final_d) = found_d else {
        // Edit distance exceeds `MYERS_MAX_EDIT_DISTANCE`: degrade safely to a single
        // delete-then-insert block for the trimmed middle window.
        let mut fallback = Vec::with_capacity(n + m);
        fallback.resize(n, LineDiffOp::Delete);
        fallback.resize(n + m, LineDiffOp::Insert);
        return fallback;
    };

    let mut ops_rev = Vec::with_capacity(n + m);
    let mut x = n;
    let mut y = m;

    for step in (1..=final_d).rev() {
        let prev = &trace[step - 1];
        let prev_d = (step - 1) as isize;
        let get_prev = |diag: isize| -> usize { prev[((diag + prev_d) / 2) as usize] };

        let k = x as isize - y as isize;
        let step_isize = step as isize;
        let prev_k = if k == -step_isize
            || (k != step_isize && get_prev(k - 1) < get_prev(k + 1))
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = get_prev(prev_k);
        let prev_y = (prev_x as isize - prev_k) as usize;

        while x > prev_x && y > prev_y {
            ops_rev.push(LineDiffOp::Equal);
            x -= 1;
            y -= 1;
        }
        if x == prev_x {
            ops_rev.push(LineDiffOp::Insert);
        } else {
            ops_rev.push(LineDiffOp::Delete);
        }
        x = prev_x;
        y = prev_y;
    }

    while x > 0 && y > 0 {
        ops_rev.push(LineDiffOp::Equal);
        x -= 1;
        y -= 1;
    }
    debug_assert_eq!(x, 0);
    debug_assert_eq!(y, 0);

    ops_rev.reverse();
    ops_rev
}

/// Builds a multi-hunk unified diff with 3 context lines (merging adjacent/overlapping hunks)
/// after normalizing `\r\n` / `\r` line endings. Returns an empty string when line contents match.
fn build_unified_diff(old_text: &str, new_text: &str) -> String {
    let old_norm = normalize_diff_newlines(old_text);
    let new_norm = normalize_diff_newlines(new_text);
    let old_lines: Vec<&str> = old_norm.lines().collect();
    let new_lines: Vec<&str> = new_norm.lines().collect();

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    if old_end == prefix && new_end == prefix {
        return String::new();
    }

    let mid_ops = compute_myers_line_ops(&old_lines[prefix..old_end], &new_lines[prefix..new_end]);
    let suffix_len = old_lines.len() - old_end;

    let mut entries: Vec<DiffEntry<'_>> =
        Vec::with_capacity(prefix + mid_ops.len() + suffix_len);
    for (idx, &text) in old_lines.iter().enumerate().take(prefix) {
        entries.push(DiffEntry::Equal {
            old_idx: idx,
            new_idx: idx,
            text,
        });
    }

    // Emit middle edit script while normalizing each contiguous change run to Deletions first,
    // then Insertions, for standard unified diff readability.
    let mut old_cursor = prefix;
    let mut new_cursor = prefix;
    let mut pending_deletes: Vec<DiffEntry<'_>> = Vec::new();
    let mut pending_inserts: Vec<DiffEntry<'_>> = Vec::new();
    fn flush_pending<'a>(
        entries: &mut Vec<DiffEntry<'a>>,
        deletes: &mut Vec<DiffEntry<'a>>,
        inserts: &mut Vec<DiffEntry<'a>>,
    ) {
        entries.append(deletes);
        entries.append(inserts);
    }

    for op in mid_ops {
        match op {
            LineDiffOp::Equal => {
                flush_pending(&mut entries, &mut pending_deletes, &mut pending_inserts);
                entries.push(DiffEntry::Equal {
                    old_idx: old_cursor,
                    new_idx: new_cursor,
                    text: old_lines[old_cursor],
                });
                old_cursor += 1;
                new_cursor += 1;
            }
            LineDiffOp::Delete => {
                pending_deletes.push(DiffEntry::Delete {
                    old_idx: old_cursor,
                    text: old_lines[old_cursor],
                });
                old_cursor += 1;
            }
            LineDiffOp::Insert => {
                pending_inserts.push(DiffEntry::Insert {
                    new_idx: new_cursor,
                    text: new_lines[new_cursor],
                });
                new_cursor += 1;
            }
        }
    }
    flush_pending(&mut entries, &mut pending_deletes, &mut pending_inserts);

    for (offset_idx, &text) in old_lines[old_end..].iter().enumerate() {
        entries.push(DiffEntry::Equal {
            old_idx: old_end + offset_idx,
            new_idx: new_end + offset_idx,
            text,
        });
    }

    // Collect contiguous changed entry ranges and expand each by `UNIFIED_DIFF_CONTEXT_LINES`,
    // merging overlapping or directly adjacent hunk windows.
    let mut hunk_ranges: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < entries.len() {
        if matches!(entries[idx], DiffEntry::Equal { .. }) {
            idx += 1;
            continue;
        }
        let change_start = idx;
        while idx < entries.len() && !matches!(entries[idx], DiffEntry::Equal { .. }) {
            idx += 1;
        }
        let change_end = idx;
        let win_start = change_start.saturating_sub(UNIFIED_DIFF_CONTEXT_LINES);
        let win_end = (change_end + UNIFIED_DIFF_CONTEXT_LINES).min(entries.len());

        if let Some(last) = hunk_ranges.last_mut()
            && win_start <= last.1
        {
            last.1 = last.1.max(win_end);
        } else {
            hunk_ranges.push((win_start, win_end));
        }
    }

    if hunk_ranges.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    for (hunk_ix, (win_start, win_end)) in hunk_ranges.into_iter().enumerate() {
        let slice = &entries[win_start..win_end];
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        let mut first_old: Option<usize> = None;
        let mut first_new: Option<usize> = None;

        for entry in slice {
            match *entry {
                DiffEntry::Equal {
                    old_idx, new_idx, ..
                } => {
                    if first_old.is_none() {
                        first_old = Some(old_idx + 1);
                    }
                    if first_new.is_none() {
                        first_new = Some(new_idx + 1);
                    }
                    old_count += 1;
                    new_count += 1;
                }
                DiffEntry::Delete { old_idx, .. } => {
                    if first_old.is_none() {
                        first_old = Some(old_idx + 1);
                    }
                    old_count += 1;
                }
                DiffEntry::Insert { new_idx, .. } => {
                    if first_new.is_none() {
                        first_new = Some(new_idx + 1);
                    }
                    new_count += 1;
                }
            }
        }

        let old_start = first_old.unwrap_or(0);
        let new_start = first_new.unwrap_or(0);
        if hunk_ix > 0 {
            out.push('\n');
        }
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"),
        );
        for entry in slice {
            out.push('\n');
            match *entry {
                DiffEntry::Equal { text, .. } => {
                    out.push(' ');
                    out.push_str(text);
                }
                DiffEntry::Delete { text, .. } => {
                    out.push('-');
                    out.push_str(text);
                }
                DiffEntry::Insert { text, .. } => {
                    out.push('+');
                    out.push_str(text);
                }
            }
        }
    }

    out
}

#[cfg(test)]
pub(crate) mod test_fixture {
    use super::*;

    /// Reusable Node.js Fake `agy acp --stdio` subprocess fixture (`M3-01` & `M3-02`).
    ///
    /// Supports:
    /// - `initialize` (protocolVersion=1, agentCapabilities.loadSession=true)
    /// - `session/new` & `session/load` (restoring persisted `sessionId` + optional history replay)
    /// - `session/set_mode` & `session/set_config_option` (updating model/thought_level + emitting updates)
    /// - `session/prompt` (including concurrent steering while a prompt is in flight!)
    /// - `session/cancel` (JSON-RPC notification aborting in-flight prompts with `stopReason: "cancelled"`)
    /// - `session/update` notifications: `agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
    ///   `tool_call_update` (with `diff` content), `usage_update`, `config_option_update`,
    ///   `current_mode_update`, `session_info_update`
    /// - Bidirectional server requests: `session/request_permission`, `elicitation/create`
    ///   (single-select, multi-select, text), unknown method (asserting `-32601`), reused peer
    ///   JSON-RPC request IDs across cold restarts, and simulated mid-interaction crash
    /// - Optional grandchild process inside the same Windows Job Object to prove zero-survivor teardown.
    pub const FAKE_AGY_ACP_NODE_SCRIPT: &str = r#"
const fs = require('fs');
const path = require('path');
const readline = require('readline');
const { spawn } = require('child_process');

const stateDir = process.env.FAKE_AGY_STATE_DIR || process.cwd();
const spawnGrandchild = process.env.FAKE_AGY_SPAWN_GRANDCHILD === '1';
const exitDelayMs = Number(process.env.FAKE_AGY_EXIT_DELAY_MS || '0') || 0;
const loadReplayCount = Math.max(1, Number(process.env.FAKE_AGY_LOAD_REPLAY_COUNT || '1') || 1);
const loadInterleaveEvents = process.env.FAKE_AGY_LOAD_INTERLEAVE_EVENTS === '1';
const loadModeOverride = (process.env.FAKE_AGY_LOAD_MODE || '').trim();
const logPath = path.join(stateDir, 'agy-wire.log');
fs.mkdirSync(stateDir, { recursive: true });

let grandchild = null;
if (spawnGrandchild) {
  grandchild = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {
    stdio: 'ignore',
    windowsHide: true,
  });
}

function log(obj) {
  fs.appendFileSync(logPath, JSON.stringify(obj) + '\n', 'utf8');
}

function writeMsg(obj) {
  process.stdout.write(JSON.stringify(obj) + '\n');
}

let sessionId = null;
let currentMode = 'default';
let currentModel = 'gemini-4-neon';
let currentThought = 'high';
let serverReqSeq = 0;
let activePrompts = []; // Array<{ id, cancelled, timer }>
let pendingServerCallbacks = new Map(); // id -> (msg) => void
let promptReplyCount = new Map(); // id -> count

function makeConfigOptions() {
  return [
    {
      id: 'model',
      name: 'Model',
      category: 'model',
      type: 'select',
      currentValue: currentModel,
      options: [
        { value: 'gemini-4-neon', name: 'Gemini 4 Neon' },
        { value: 'gemini-4-hydrogen', name: 'Gemini 4 Hydrogen' },
      ],
    },
    {
      id: 'thought_level',
      name: 'Thought Level',
      type: 'select',
      currentValue: currentThought,
      options: [
        { value: 'low', name: 'Low' },
        { value: 'medium', name: 'Medium' },
        { value: 'high', name: 'High' },
        { value: 'xhigh', name: 'XHigh' },
      ],
    },
  ];
}

function sendUpdate(update) {
  writeMsg({
    jsonrpc: '2.0',
    method: 'session/update',
    params: { sessionId, update },
  });
}

function sendServerRequest(method, params, explicitId) {
  const id = explicitId !== undefined ? explicitId : ++serverReqSeq;
  return new Promise((resolve) => {
    pendingServerCallbacks.set(String(id), (msg) => {
      log({ event: 'server_request_reply', id, method, msg });
      resolve(msg);
    });
    writeMsg({ jsonrpc: '2.0', id, method, params });
  });
}

function finishPrompt(entry, stopReason, usage) {
  if (entry.done) return;
  entry.done = true;
  if (entry.timer) clearTimeout(entry.timer);
  activePrompts = activePrompts.filter((p) => p !== entry);
  writeMsg({
    jsonrpc: '2.0',
    id: entry.id,
    result: Object.assign({ stopReason }, usage ? { usage } : {}),
  });
}

function cancelAllActivePrompts() {
  const copy = activePrompts.slice();
  for (const p of copy) {
    p.cancelled = true;
    finishPrompt(p, 'cancelled', null);
  }
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

rl.on('line', async (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let msg;
  try {
    msg = JSON.parse(trimmed);
  } catch {
    return;
  }
  log({ event: 'recv', msg });

  // Response to a Server -> Client bidirectional request
  if (msg.method === undefined && msg.id !== undefined) {
    const key = String(msg.id);
    const seen = (promptReplyCount.get(key) || 0) + 1;
    promptReplyCount.set(key, seen);
    log({ event: 'client_reply_count', id: msg.id, count: seen, msg });
    const cb = pendingServerCallbacks.get(key);
    if (cb) {
      pendingServerCallbacks.delete(key);
      cb(msg);
    }
    return;
  }

  const method = msg.method;
  const params = msg.params || {};

  if (method === 'initialize') {
    writeMsg({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        protocolVersion: 1,
        agentInfo: { name: 'Fake agy ACP', version: '1.5.30-fake' },
        agentCapabilities: {
          loadSession: true,
          sessionCapabilities: { load: {}, resume: {}, close: {} },
        },
      },
    });
    return;
  }

  if (method === 'session/new') {
    sessionId = 'agy-sess-' + Date.now() + '-' + Math.floor(Math.random() * 10000);
    writeMsg({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        sessionId,
        models: {
          currentModelId: currentModel,
          availableModels: [
            { modelId: 'gemini-4-neon', name: 'Gemini 4 Neon' },
            { modelId: 'gemini-4-hydrogen', name: 'Gemini 4 Hydrogen' },
          ],
        },
        modes: {
          currentModeId: currentMode,
          availableModes: [
            { id: 'default', name: 'Default', description: 'Ask before edits and commands.' },
            { id: 'accept-edits', name: 'Accept edits', description: 'Approve workspace file edits automatically.' },
            { id: 'auto', name: 'Auto', description: 'Approve edits and safe commands automatically.' },
            { id: 'plan', name: 'Plan', description: 'Plan carefully before executing a task.' },
          ],
        },
        configOptions: makeConfigOptions(),
      },
    });
    return;
  }

  if (method === 'session/load') {
    sessionId = params.sessionId;
    // Simulate ACP history replay chunks during session/load (must not duplicate in SQLite
    // and must not deadlock/drop events even when > 1024 frames are replayed).
    if (loadReplayCount === 1 && !loadInterleaveEvents) {
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: '[replayed history]' },
      });
    } else {
      for (let i = 0; i < loadReplayCount; i++) {
        if (i % 5 === 0) {
          sendUpdate({
            sessionUpdate: 'user_message_chunk',
            content: { type: 'text', text: `[replayed history user ${i}]` },
          });
        } else if (i % 5 === 1) {
          sendUpdate({
            sessionUpdate: 'agent_thought_chunk',
            content: { type: 'text', text: `[replayed history thought ${i}]` },
          });
        } else if (i % 5 === 2) {
          sendUpdate({
            sessionUpdate: 'tool_call',
            toolCallId: `replay-tool-${i}`,
            name: 'read_file',
            title: `Replayed read ${i}`,
            kind: 'read',
            status: 'in_progress',
          });
        } else if (i % 5 === 3) {
          sendUpdate({
            sessionUpdate: 'tool_call_update',
            toolCallId: `replay-tool-${i - 1}`,
            status: 'completed',
            rawOutput: `[replayed history tool output ${i}]`,
          });
        } else {
          sendUpdate({
            sessionUpdate: 'agent_message_chunk',
            content: { type: 'text', text: `[replayed history ${i}]` },
          });
        }

        if (loadInterleaveEvents) {
          if (i === 100) {
            sendUpdate({
              sessionUpdate: 'available_commands_update',
              availableCommands: [
                { name: 'plan', description: 'Enter plan mode', input: { hint: '[goal]' } },
                { name: 'compact', description: 'Compact session context' },
                { name: 'review', description: 'Review current diff and tests' },
                { name: 'swarm', description: 'Launch multi-agent swarm' },
                { name: 'teamwork', description: 'Start multi-agent teamwork' },
                { name: 'run-workflow', description: 'Run python workflow orchestration' },
                { name: 'boost', description: 'Deep multi-perspective boost mode' },
              ],
            });
          } else if (i === 600) {
            sendUpdate({
              sessionUpdate: 'plan',
              entries: [
                { content: 'Drain session/load replay', status: 'in_progress' },
                { content: 'Deliver interleaved controls', status: 'pending' },
              ],
            });
          } else if (i === 1100) {
            // Fire-and-forget bidirectional permission request (must NOT block session/load response)
            void sendServerRequest(
              'session/request_permission',
              {
                sessionId,
                toolCall: {
                  toolCallId: 'call-load-perm-701',
                  name: 'run_command',
                  title: 'Approve resumed command',
                  kind: 'execute',
                  args: { CommandLine: 'cargo test --lib' },
                },
                options: [
                  { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
                  { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
                ],
              },
              701
            );
          } else if (i === 1500) {
            sendUpdate({ sessionUpdate: 'session_info_update', title: '冷续超长回放核验' });
            sendUpdate({ sessionUpdate: 'usage_update', used: 9000, size: 1000000 });
          } else if (i === 1900) {
            void sendServerRequest(
              'elicitation/create',
              {
                sessionId,
                mode: 'form',
                message: 'Confirm resumed deployment target',
                requestedSchema: {
                  type: 'object',
                  title: 'Resumed Target',
                  properties: {
                    env: {
                      type: 'string',
                      title: 'Select environment',
                      oneOf: [
                        { const: 'staging', title: 'Staging' },
                        { const: 'prod', title: 'Production' },
                      ],
                    },
                  },
                  required: ['env'],
                },
              },
              702
            );
          } else if (i === 2300) {
            currentMode = 'plan';
            sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: 'plan' });
            sendUpdate({ sessionUpdate: 'config_option_update', configOptions: makeConfigOptions() });
          }
        }
      }
    }
    if (loadModeOverride) {
      currentMode = loadModeOverride;
    }
    writeMsg({
      jsonrpc: '2.0',
      id: msg.id,
      result: {
        modes: {
          currentModeId: currentMode,
          availableModes: [
            { id: 'default', name: 'Default', description: 'Ask before edits and commands.' },
            { id: 'accept-edits', name: 'Accept edits', description: 'Approve workspace file edits automatically.' },
            { id: 'auto', name: 'Auto', description: 'Approve edits and safe commands automatically.' },
            { id: 'plan', name: 'Plan', description: 'Plan carefully before executing a task.' },
          ],
        },
        configOptions: makeConfigOptions(),
      },
    });
    return;
  }

  if (method === 'session/set_mode') {
    const requested = String((params && params.modeId) || '').trim();
    const allowed = ['default', 'accept-edits', 'auto', 'plan'];
    if (!allowed.includes(requested)) {
      writeMsg({
        jsonrpc: '2.0',
        id: msg.id,
        error: { code: -32602, message: 'unsupported modeId: ' + requested },
      });
      return;
    }
    currentMode = requested;
    log({ event: 'session_set_mode', sessionId: params.sessionId, modeId: currentMode });
    sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: currentMode });
    writeMsg({ jsonrpc: '2.0', id: msg.id, result: {} });
    return;
  }

  if (method === 'session/set_config_option') {
    if (params.configId === 'model') currentModel = String(params.value);
    if (params.configId === 'thought_level') currentThought = String(params.value);
    const updated = makeConfigOptions();
    sendUpdate({ sessionUpdate: 'config_option_update', configOptions: updated });
    writeMsg({ jsonrpc: '2.0', id: msg.id, result: { configOptions: updated } });
    return;
  }

  if (method === 'session/cancel') {
    log({ event: 'session_cancel', sessionId: params.sessionId });
    cancelAllActivePrompts();
    return;
  }

  if (method === 'session/prompt') {
    const promptText = ((params.prompt && params.prompt[0] && params.prompt[0].text) || '').trim();
    const entry = { id: msg.id, cancelled: false, done: false, timer: null };

    // Concurrent steering prompt while a primary prompt is in flight
    if (activePrompts.length > 0 && promptText.startsWith('STEER:')) {
      activePrompts.push(entry);
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: ` [steered:${promptText.slice(6)}]` },
      });
      // Resolve both primary and steer prompts cleanly
      const copy = activePrompts.slice();
      for (const p of copy) {
        finishPrompt(p, 'end_turn', { inputTokens: 120, outputTokens: 45, totalTokens: 165 });
      }
      return;
    }

    activePrompts.push(entry);

    if (promptText === 'WAIT_FOR_STEER') {
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Working on slow task...' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Initial partial output' },
      });
      // Stay open until STEER:... or session/cancel arrives
      return;
    }

    if (promptText === 'FULL_PROJECTION') {
      sendUpdate({ sessionUpdate: 'session_info_update', title: 'ACP 投影验证会话' });
      sendUpdate({ sessionUpdate: 'current_mode_update', currentModeId: 'plan' });
      sendUpdate({ sessionUpdate: 'config_option_update', configOptions: makeConfigOptions() });
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Step 1: inspect files. ' },
      });
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Step 2: apply edit.' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-1',
        name: 'edit_file',
        title: 'Edit src/main.rs',
        kind: 'edit',
        status: 'in_progress',
        rawInput: { target_file: 'src/main.rs' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-1',
        status: 'completed',
        content: [
          {
            type: 'diff',
            path: 'src/main.rs',
            oldText: 'fn main() {\n    println!("old");\n}',
            newText: 'fn main() {\n    println!("new");\n}',
          },
        ],
      });
      sendUpdate({
        sessionUpdate: 'usage_update',
        used: 12800,
        size: 1000000,
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Hello ' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: `from agy (${currentModel}/${currentThought})!` },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 100, outputTokens: 20, totalTokens: 120 });
      return;
    }

    if (promptText === 'PERMISSION_AND_ELICIT_AND_UNKNOWN') {
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-perm-1',
        name: 'run_command',
        title: 'Run cargo check',
        kind: 'execute',
        status: 'pending',
        args: { CommandLine: 'cargo check', Cwd: 'D:\\demo' },
      });
      // 1. Unknown bidirectional request (must immediately get JSON-RPC -32601)
      const unknownResp = await sendServerRequest('custom/unsupported_probe', { sessionId }, 901);
      log({ event: 'unknown_resp', unknownResp });

      // 2. Permission request (reuse fixed peer id 101 to verify restart uniqueness!)
      const permResp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: {
            toolCallId: 'call-perm-1',
            name: 'run_command',
            title: 'Run cargo check',
            kind: 'execute',
            args: { CommandLine: 'cargo check', Cwd: 'D:\\demo' },
          },
          options: [
            { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'allow-session', name: 'Allow session', kind: 'allow_session' },
            { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          ],
        },
        101
      );
      if (entry.cancelled) return;

      // 3. Elicitation single-select + multi-select + free-text
      const elicitSingle = await sendServerRequest(
        'elicitation/create',
        {
          sessionId,
          toolCallId: 'call-perm-1',
          mode: 'form',
          message: 'Choose target profile',
          requestedSchema: {
            type: 'object',
            title: 'Build Profile',
            properties: {
              profile: {
                type: 'string',
                title: 'Select build profile',
                oneOf: [
                  { const: 'debug', title: 'Debug', description: 'Fast compile' },
                  { const: 'release', title: 'Release', description: 'Optimized binary' },
                ],
              },
              profile_other: { type: 'string' },
            },
            required: ['profile'],
          },
        },
        102
      );
      if (entry.cancelled) return;

      const elicitMulti = await sendServerRequest(
        'elicitation/create',
        {
          sessionId,
          mode: 'form',
          message: 'Select features to enable',
          requestedSchema: {
            type: 'object',
            title: 'Feature Flags',
            properties: {
              features: {
                type: 'array',
                title: 'Pick one or more features',
                items: {
                  oneOf: [
                    { const: 'telemetry', title: 'Telemetry' },
                    { const: 'cache', title: 'Cache' },
                  ],
                },
              },
            },
          },
        },
        103
      );
      if (entry.cancelled) return;

      const elicitText = await sendServerRequest(
        'elicitation/create',
        {
          sessionId,
          mode: 'form',
          message: 'Enter release tag',
          requestedSchema: {
            type: 'object',
            title: 'Release Tag',
            properties: {
              tag: { type: 'string', title: 'Version tag' },
            },
            required: ['tag'],
          },
        },
        104
      );
      if (entry.cancelled) return;

      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-perm-1',
        status: 'completed',
        rawOutput: 'check ok',
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: {
          type: 'text',
          text:
            'RESOLVED:' +
            JSON.stringify({
              unknownCode: unknownResp && unknownResp.error && unknownResp.error.code,
              perm: permResp && permResp.result,
              single: elicitSingle && elicitSingle.result,
              multi: elicitMulti && elicitMulti.result,
              text: elicitText && elicitText.result,
            }),
        },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText === 'REUSED_PEER_ID_PERM') {
      // Intentionally reuse peer request id 101 across turns / cold restarts!
      const permResp = await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: {
            toolCallId: 'call-1',
            name: 'run_command',
            title: 'Reused Peer ID Command',
            kind: 'execute',
            args: { CommandLine: 'echo reused' },
          },
          options: [
            { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          ],
        },
        101
      );
      if (entry.cancelled) return;
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: {
          type: 'text',
          text: 'REUSED_DONE:' + JSON.stringify(permResp && permResp.result),
        },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText === 'HOLD_PENDING_FOR_CANCEL') {
      await sendServerRequest(
        'session/request_permission',
        {
          sessionId,
          toolCall: {
            toolCallId: 'call-cancel-1',
            name: 'run_command',
            title: 'Dangerous command',
            kind: 'execute',
            args: { CommandLine: 'rm -rf temp' },
          },
          options: [
            { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
            { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          ],
        },
        201
      );
      return;
    }

    if (promptText === 'CRASH_WHILE_PENDING') {
      // Emit permission request then crash immediately after a short delay
      writeMsg({
        jsonrpc: '2.0',
        id: 301,
        method: 'session/request_permission',
        params: {
          sessionId,
          toolCall: {
            toolCallId: 'call-crash-1',
            name: 'run_command',
            title: 'Crashing tool',
            kind: 'execute',
            args: { CommandLine: 'crash-me' },
          },
          options: [{ optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' }],
        },
      });
      setTimeout(() => {
        process.stderr.write('simulated fatal agy crash\n');
        process.exit(42);
      }, 150);
      return;
    }

    if (promptText === 'STREAM_HOLD_FOR_STOP') {
      sendUpdate({
        sessionUpdate: 'agent_thought_chunk',
        content: { type: 'text', text: 'Inspecting reclaim state before stop.' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Partial agy streamed reply before StopTurn' },
      });
      // Stay open until session/cancel arrives
      return;
    }

    if (promptText === 'SPAWN_BG_AND_DAEMON_AND_CRON') {
      // 1. Finite run_command background task (MUST be tracked)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-bg-cmd',
        name: 'run_command',
        title: 'Run long cargo test',
        kind: 'execute',
        status: 'in_progress',
        args: { CommandLine: 'cargo test --long', IsDaemon: false },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-bg-cmd',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-1`,
      });
      // 2. Persistent daemon run_command (MUST be excluded)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-daemon-cmd',
        name: 'run_command',
        title: 'Start dev server daemon',
        kind: 'execute',
        status: 'in_progress',
        args: { CommandLine: 'npm run dev', IsDaemon: true },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-daemon-cmd',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-2`,
      });
      // 3. One-shot schedule timer (MUST be tracked)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-oneshot-sched',
        name: 'schedule',
        title: 'One-shot 30s check',
        kind: 'other',
        status: 'in_progress',
        args: { DurationSeconds: 30, Prompt: 'Check test status' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-oneshot-sched',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-3`,
      });
      // 4. Recurring cron schedule (MUST be excluded)
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-cron-sched',
        name: 'schedule',
        title: 'Periodic cron watcher',
        kind: 'other',
        status: 'in_progress',
        args: { CronExpression: '*/5 * * * *', Prompt: 'Periodic poll' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-cron-sched',
        status: 'completed',
        rawOutput: `Tool is running as a background task with task id: ${sessionId}/task-4`,
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'Foreground turn ended while background tasks continue.' },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 30, outputTokens: 20, totalTokens: 50 });
      return;
    }

    if (promptText.startsWith('KILL_BG_TASK:')) {
      const targetTaskId = promptText.slice('KILL_BG_TASK:'.length).trim();
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-kill-task',
        name: 'manage_task',
        title: 'Kill background task',
        kind: 'other',
        status: 'in_progress',
        args: { Action: 'kill', TaskId: targetTaskId },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-kill-task',
        status: 'completed',
        rawOutput: `Killed task ${targetTaskId}`,
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: `Cancelled ${targetTaskId}` },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText.startsWith('SPAWN_SUBAGENT:')) {
      const subId = promptText.slice('SPAWN_SUBAGENT:'.length).trim();
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-subagent-' + subId,
        name: 'invoke_subagent',
        title: 'Spawn research subagent',
        kind: 'other',
        status: 'in_progress',
        args: { TypeName: 'research', Role: 'Background Auditor', Prompt: 'Audit modules' },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-subagent-' + subId,
        status: 'completed',
        rawOutput: { conversationId: subId, status: 'started' },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: `Spawned subagent ${subId}` },
      });
      finishPrompt(entry, 'end_turn', null);
      return;
    }

    if (promptText === 'PLAN_UPDATES') {
      sendUpdate({
        sessionUpdate: 'plan',
        entries: [
          { content: '核实协议字段', status: 'completed', priority: 'high' },
          { content: '实现核心解析', status: 'in_progress', priority: 'medium' },
          { content: '核对冷续逻辑', status: 'pending', priority: 'low' },
        ],
      });
      sendUpdate({
        sessionUpdate: 'plan',
        entries: [
          { content: '核实协议字段', status: 'completed', priority: 'high' },
          { content: '实现核心解析', status: 'completed', priority: 'medium' },
          { content: '核对冷续逻辑', status: 'in_progress', priority: 'high' },
        ],
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'PLAN_UPDATES_DONE' },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 20, outputTokens: 10, totalTokens: 30 });
      return;
    }

    if (promptText === 'UPDATE_STEPS_PLAN') {
      // Mirrors live `agy.EXE v1.5.30` wire capture: update_steps emitted via tool_call/tool_call_update.
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-plan-1',
        name: 'update_steps',
        kind: 'other',
        title: 'Run update_steps',
        status: 'in_progress',
        args: {
          steps: [
            { title: '步骤一：检查协议', status: 'in_progress' },
            { title: '步骤二：解析字段', status: 'pending' },
            { title: '步骤三：输出结论', status: 'pending' },
          ],
        },
      });
      sendUpdate({
        sessionUpdate: 'tool_call_update',
        toolCallId: 'call-plan-1',
        name: 'update_steps',
        kind: 'other',
        title: 'Run update_steps',
        status: 'completed',
        args: {
          steps: [
            { title: '步骤一：检查协议', status: 'in_progress' },
            { title: '步骤二：解析字段', status: 'pending' },
            { title: '步骤三：输出结论', status: 'pending' },
          ],
        },
      });
      sendUpdate({
        sessionUpdate: 'tool_call',
        toolCallId: 'call-plan-2',
        name: 'update_steps',
        kind: 'other',
        title: 'Run update_steps',
        status: 'completed',
        args: {
          steps: [
            { title: '步骤一：检查协议', status: 'done' },
            { title: '步骤二：解析字段', status: 'in_progress' },
            { title: '步骤三：输出结论', status: 'pending' },
          ],
        },
      });
      sendUpdate({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: 'UPDATE_STEPS_PLAN_DONE' },
      });
      finishPrompt(entry, 'end_turn', { inputTokens: 22, outputTokens: 12, totalTokens: 34 });
      return;
    }

    // Default echo reply
    sendUpdate({
      sessionUpdate: 'agent_message_chunk',
      content: { type: 'text', text: `AGY_ECHO(${sessionId}): ${promptText}` },
    });
    finishPrompt(entry, 'end_turn', { inputTokens: 10, outputTokens: 12, totalTokens: 22 });
  }
});

rl.on('close', () => {
  const finishExit = () => {
    if (grandchild) {
      try { grandchild.kill(); } catch {}
    }
    process.exit(0);
  };
  if (exitDelayMs > 0) {
    setTimeout(finishExit, exitDelayMs);
  } else {
    finishExit();
  }
});
"#;

    /// Writes the Fake agy ACP Node.js script under `state_dir` and returns `(AgyLaunchConfig, wire_log_path)`.
    pub fn create_fake_agy_launch_config(
        state_dir: &Path,
        cwd: &Path,
        spawn_grandchild: bool,
    ) -> (AgyLaunchConfig, PathBuf) {
        std::fs::create_dir_all(state_dir).expect("create fake agy state dir");
        let script_path = state_dir.join("fake-agy-acp.cjs");
        std::fs::write(&script_path, FAKE_AGY_ACP_NODE_SCRIPT).expect("write fake agy script");
        let log_path = state_dir.join("agy-wire.log");
        let cfg = AgyLaunchConfig {
            harness: HarnessKind::Agy,
            program: PathBuf::from("node"),
            args: vec![script_path.to_string_lossy().into_owned()],
            cwd: Some(cwd.to_path_buf()),
            env: vec![
                (
                    "FAKE_AGY_STATE_DIR".to_string(),
                    state_dir.to_string_lossy().into_owned(),
                ),
                (
                    "FAKE_AGY_SPAWN_GRANDCHILD".to_string(),
                    if spawn_grandchild { "1" } else { "0" }.to_string(),
                ),
            ],
        };
        (cfg, log_path)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixture::create_fake_agy_launch_config;
    use super::*;
    use crate::process::{ProcessTreeSampler, discover_agy_binary_detailed};

    #[test]
    fn model_thinking_levels_follow_agy_variants_when_switching_models() {
        let session = parse_session_open_result(
            json!({
                "sessionId": "probe",
                "models": {"currentModelId": "carbon-high", "availableModels": [
                    {"modelId": "neon-xhigh"}, {"modelId": "neon-high"},
                    {"modelId": "neon-low"}, {"modelId": "neon-max"},
                    {"modelId": "carbon-high"}, {"modelId": "carbon-low"}
                ]},
                "configOptions": [
                    {"id": "model", "currentValue": "carbon", "options": [
                        {"value": "carbon"}, {"value": "neon"}
                    ]},
                    {"id": "thought_level", "currentValue": "high", "options": [
                        {"value": "low"}, {"value": "high"}
                    ]}
                ]
            }),
            None,
        )
        .unwrap();
        let (models, levels, _, _) = session.project_catalog();
        let mut store = crate::model::WorkbenchStore::empty_for_persistence();
        store.set_new_thread_harness(HarnessKind::Agy);
        store.apply_models_loaded(HarnessKind::Agy, models);
        store.apply_thinking_levels_loaded(HarnessKind::Agy, levels);
        assert!(store.select_model("neon"));
        assert_eq!(
            store.active_thinking_levels(),
            [
                ThinkingLevel::Low,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
                ThinkingLevel::Max,
            ]
        );
        store.set_thinking_level(ThinkingLevel::XHigh);
        assert!(store.select_model("carbon"));
        assert_eq!(
            store.active_thinking_levels(),
            [ThinkingLevel::Low, ThinkingLevel::High]
        );
        assert_eq!(store.thinking_level, ThinkingLevel::High);
    }

    #[test]
    fn model_thinking_levels_resolve_exact_agy_wire_values() {
        let opts = parse_config_options(Some(&json!([{
            "id": "thought_level", "currentValue": "xhigh", "options": [
                {"value": "none"}, {"value": "minimal"}, {"value": "low"},
                {"value": "xhigh"}, {"value": "max"}, {"value": "ultra"}
            ]
        }])));
        let (_, levels, _, current) = project_agy_config_options(&opts, &[], None);
        assert_eq!(current, Some(ThinkingLevel::XHigh));
        let values: Vec<_> = levels
            .into_iter()
            .map(|level| resolve_agy_thought_level_target(&opts, level).unwrap().1)
            .collect();
        assert_eq!(values, ["none", "minimal", "low", "xhigh", "max", "ultra"]);
        let legacy = parse_config_options(Some(&json!([{
            "id": "thought_level", "options": [{"value": "high"}, {"value": "xhigh"}]
        }])));
        assert_eq!(
            resolve_agy_thought_level_target(&legacy, ThinkingLevel::Max)
                .unwrap()
                .1,
            "xhigh"
        );
        assert!(resolve_agy_thought_level_target(&legacy, ThinkingLevel::Ultra).is_none());
    }

    #[test]
    fn agy_acp_client_covers_all_methods_updates_steer_cancel_and_zero_job_survivors() {
        let dir = std::env::temp_dir().join(format!(
            "gpui-workbench-agy-client-e2e-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let (cfg, _log_path) = create_fake_agy_launch_config(&dir, &ws, true);

        let mut client = AgyClient::spawn(&cfg).expect("spawn fake agy acp");
        let job = client.job().expect("Job Object handle");
        let root_pid = client.root_pid().expect("root pid");

        let init = client.initialize().expect("initialize");
        assert_eq!(init.protocol_version, 1);
        assert!(init.supports_load_session);

        let opened = client
            .session_new(&ws.to_string_lossy(), &[])
            .expect("session/new");
        let sid = opened.session_id.clone();
        assert!(!sid.is_empty());

        // set_mode & set_config_option
        client.session_set_mode(&sid, "auto").expect("set_mode");
        let updated_cfg = client
            .session_set_config_option(&sid, "model", "gemini-4-hydrogen")
            .expect("set_config_option model");
        assert_eq!(
            updated_cfg
                .iter()
                .find(|c| c.id == "model")
                .map(|c| c.current_value.as_str()),
            Some("gemini-4-hydrogen")
        );
        let _ = client
            .session_set_config_option(&sid, "thought_level", "xhigh")
            .expect("set_config_option thought_level");

        // Concurrent steer while prompt is active
        let p1 = client
            .session_prompt_async(&sid, "WAIT_FOR_STEER")
            .expect("prompt 1");
        let mut saw_partial = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_partial {
            if let Ok(AgyEvent::SessionUpdate {
                update: AgySessionUpdate::AgentText { text, .. },
                ..
            }) = client.event_receiver().recv_timeout(Duration::from_millis(200))
                && text.contains("Initial partial")
            {
                saw_partial = true;
            }
        }
        assert!(saw_partial, "must receive streaming chunk before steering");

        let p2 = client
            .session_prompt_async(&sid, "STEER:focus-now")
            .expect("concurrent steer prompt");
        let mut completed_ids = Vec::new();
        let mut saw_steered_text = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && completed_ids.len() < 2 {
            match client.event_receiver().recv_timeout(Duration::from_millis(200)) {
                Ok(AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::AgentText { text, .. },
                    ..
                }) if text.contains("[steered:focus-now]") => {
                    saw_steered_text = true;
                }
                Ok(AgyEvent::PromptCompleted { request_id, .. }) => {
                    completed_ids.push(request_id);
                }
                _ => {}
            }
        }
        assert!(saw_steered_text, "steer update must stream back");
        assert!(completed_ids.contains(&p1) && completed_ids.contains(&p2));

        // session/cancel notification aborts an in-flight prompt cleanly
        let p3 = client
            .session_prompt_async(&sid, "WAIT_FOR_STEER")
            .expect("prompt 3");
        client.session_cancel(&sid).expect("session/cancel");
        let mut saw_cancelled = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_cancelled {
            if let Ok(AgyEvent::PromptCompleted {
                request_id,
                stop_reason,
                ..
            }) = client.event_receiver().recv_timeout(Duration::from_millis(200))
                && request_id == p3
            {
                assert_eq!(stop_reason, "cancelled");
                saw_cancelled = true;
            }
        }
        assert!(saw_cancelled, "session/cancel must settle prompt as cancelled");

        // Verify Job Object tracks root + grandchild and drains to 0 on shutdown
        let alive_before = job.alive_pids().expect("alive pids before shutdown");
        assert!(alive_before.contains(&root_pid));
        client.shutdown(Duration::from_secs(5)).expect("shutdown");
        assert!(
            job.alive_pids().unwrap().is_empty(),
            "Job Object must have zero surviving child processes after shutdown"
        );

        // Cold resume via `session/load` on a brand-new process
        let mut client2 = AgyClient::spawn(&cfg).expect("spawn second fake agy acp");
        client2.initialize().expect("init 2");
        let loaded = client2
            .session_load(&sid, &ws.to_string_lossy(), &[])
            .expect("session/load");
        assert_eq!(loaded.session_id, sid);
        client2.shutdown(Duration::from_secs(5)).expect("shutdown 2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v3_08_session_load_concurrently_drains_2500_replay_and_over_1024_control_frames_preserving_events()
    {
        use std::io::{BufRead as _, BufReader, Write as _};

        let (c2s_read, c2s_write) = std::io::pipe().expect("create c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("create s2c pipe");

        let received_replies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let received_replies_srv = Arc::clone(&received_replies);

        let server_thread = thread::spawn(move || {
            let mut reader = BufReader::new(c2s_read);
            let mut writer = s2c_write;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                if v.get("method").is_none() && v.get("id").is_some() {
                    received_replies_srv.lock().unwrap().push(v);
                    line.clear();
                    continue;
                }
                let id = v.get("id").cloned().unwrap_or(Value::Null);
                let method = v.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "session/load" {
                    let sid = v
                        .get("params")
                        .and_then(|p| p.get("sessionId"))
                        .and_then(Value::as_str)
                        .unwrap_or("sess-v308")
                        .to_string();

                    let send_update = |w: &mut std::io::PipeWriter, update: Value| {
                        let msg = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": { "sessionId": sid, "update": update },
                        });
                        writeln!(w, "{msg}").unwrap();
                    };

                    // Blast 2,500 historical replay frames (> DEFAULT_EVENT_QUEUE_CAPACITY = 1024)
                    // interleaved with control/catalog/plan/permission/elicitation events AND
                    // 1,200 retained `usage_update` control frames (> 1024) to verify concurrent drain!
                    for i in 0..2500usize {
                        match i % 5 {
                            0 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "user_message_chunk",
                                    "content": { "type": "text", "text": format!("replay-user-{i}") }
                                }),
                            ),
                            1 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": { "type": "text", "text": format!("replay-thought-{i}") }
                                }),
                            ),
                            2 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": format!("replay-tc-{i}"),
                                    "name": "read_file",
                                    "status": "in_progress"
                                }),
                            ),
                            3 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": format!("replay-tc-{}", i - 1),
                                    "status": "completed",
                                    "rawOutput": format!("replay-out-{i}")
                                }),
                            ),
                            _ => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": format!("replay-agent-{i}") }
                                }),
                            ),
                        }

                        if i < 1200 {
                            send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "usage_update",
                                    "used": (i + 1) as u64,
                                    "size": 1_000_000u64
                                }),
                            );
                        }

                        match i {
                            50 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "available_commands_update",
                                    "availableCommands": [{ "name": "plan" }, { "name": "compact" }]
                                }),
                            ),
                            700 => send_update(
                                &mut writer,
                                json!({
                                    "sessionUpdate": "plan",
                                    "entries": [{ "content": "Verify concurrent drain", "status": "in_progress" }]
                                }),
                            ),
                            1300 => {
                                writeln!(
                                    writer,
                                    "{}",
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": 501,
                                        "method": "session/request_permission",
                                        "params": {
                                            "sessionId": sid,
                                            "toolCall": {
                                                "toolCallId": "call-501",
                                                "name": "run_command",
                                                "kind": "execute",
                                                "args": { "CommandLine": "cargo test" }
                                            },
                                            "options": [
                                                { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                            ]
                                        }
                                    })
                                )
                                .unwrap();
                            }
                            1800 => {
                                writeln!(
                                    writer,
                                    "{}",
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": 502,
                                        "method": "elicitation/create",
                                        "params": {
                                            "sessionId": sid,
                                            "mode": "form",
                                            "message": "Pick branch",
                                            "requestedSchema": {
                                                "type": "object",
                                                "title": "Branch",
                                                "properties": {
                                                    "branch": { "type": "string", "title": "Branch name" }
                                                }
                                            }
                                        }
                                    })
                                )
                                .unwrap();
                            }
                            2100 => {
                                send_update(
                                    &mut writer,
                                    json!({
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": "plan"
                                    }),
                                );
                                send_update(
                                    &mut writer,
                                    json!({
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": [{
                                            "id": "model",
                                            "name": "Model",
                                            "category": "model",
                                            "type": "select",
                                            "currentValue": "gemini-4-hydrogen",
                                            "options": [{ "value": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen" }]
                                        }]
                                    }),
                                );
                                send_update(
                                    &mut writer,
                                    json!({
                                        "sessionUpdate": "session_info_update",
                                        "title": "Preserved Title"
                                    }),
                                );
                            }
                            _ => {}
                        }
                    }

                    // Send final `session/load` JSON-RPC response
                    writeln!(
                        writer,
                        "{}",
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "modes": { "currentModeId": "default", "availableModes": [] },
                                "configOptions": []
                            }
                        })
                    )
                    .unwrap();

                    // Immediately send a post-load live frame right after response (must NOT be dropped!)
                    send_update(
                        &mut writer,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": "LIVE_AFTER_LOAD" }
                        }),
                    );
                    writer.flush().unwrap();
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let started = Instant::now();
        let loaded = client
            .session_load("sess-v308", "D:\\ws", &[])
            .expect("session/load with 2500 replay + 1200 control frames must not timeout or deadlock");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "concurrent session/load drain should finish quickly, took {:?}",
            started.elapsed()
        );
        assert_eq!(loaded.session_id, "sess-v308");

        // Collect all events: retained during session/load + any immediately following on event_rx
        let mut all_events = loaded.retained_events;
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < drain_deadline {
            let has_live = all_events.iter().any(|ev| {
                matches!(
                    ev,
                    AgyEvent::SessionUpdate {
                        update: AgySessionUpdate::AgentText { text, .. },
                        ..
                    } if text == "LIVE_AFTER_LOAD"
                )
            });
            if has_live {
                break;
            }
            if let Ok(ev) = client.event_receiver().recv_timeout(Duration::from_millis(50)) {
                all_events.push(ev);
            }
        }

        // 1. ZERO historical replay frames may leak through!
        let leaked_replay = all_events.iter().any(|ev| match ev {
            AgyEvent::SessionUpdate { update, .. } => match update {
                AgySessionUpdate::UserText { text, .. }
                | AgySessionUpdate::AgentThought { text, .. } => text.starts_with("replay-"),
                AgySessionUpdate::AgentText { text, .. } => text.starts_with("replay-"),
                AgySessionUpdate::ToolCall(tc) | AgySessionUpdate::ToolUpdate(tc) => {
                    tc.tool_call_id.starts_with("replay-tc-")
                }
                _ => false,
            },
            _ => false,
        });
        assert!(!leaked_replay, "zero historical replay frames may leak after session/load");

        // 2. ALL 1,200 retained usage_update control frames (> 1024 channel capacity!) preserved!
        let usage_count = all_events
            .iter()
            .filter(|ev| {
                matches!(
                    ev,
                    AgyEvent::SessionUpdate {
                        update: AgySessionUpdate::UsageContext { .. },
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            usage_count, 1200,
            "all 1200 retained usage_update control frames (> 1024 capacity) must be preserved"
        );

        // 3. AvailableCommands, Plan, ModeUpdate, ConfigUpdate, SessionInfo, PermissionRequested, ElicitationRequested ALL preserved!
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::AvailableCommands { commands },
                ..
            } if commands.iter().any(|c| c.name == "plan")
                && commands.iter().any(|c| c.name == "compact")
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::Plan { entries },
                ..
            } if !entries.is_empty()
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ModeUpdate { current_mode_id },
                ..
            } if current_mode_id == "plan"
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ConfigUpdate { config_options },
                ..
            } if config_options.iter().any(|c| c.current_value == "gemini-4-hydrogen")
        )));
        assert!(all_events.iter().any(|ev| matches!(
            ev,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::SessionInfo { title: Some(t) },
                ..
            } if t == "Preserved Title"
        )));

        let perm_req = all_events
            .iter()
            .find_map(|ev| match ev {
                AgyEvent::PermissionRequested(req) => Some(req.clone()),
                _ => None,
            })
            .expect("PermissionRequested during session/load must be preserved");
        let elicit_req = all_events
            .iter()
            .find_map(|ev| match ev {
                AgyEvent::ElicitationRequested(req) => Some(req.clone()),
                _ => None,
            })
            .expect("ElicitationRequested during session/load must be preserved");

        // 4. Post-load live frame MUST NOT be swallowed!
        assert!(
            all_events.iter().any(|ev| matches!(
                ev,
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::AgentText { text, .. },
                    ..
                } if text == "LIVE_AFTER_LOAD"
            )),
            "live event emitted right after session/load response must be preserved"
        );

        // 5. Preserved bidirectional requests remain live and answerable on wire!
        assert!(
            client
                .reply_server_request(
                    &perm_req.request_key,
                    perm_req.build_response(&InteractionResolution::Approved { note: None }),
                )
                .expect("reply permission")
        );
        assert!(
            client
                .reply_server_request(
                    &elicit_req.request_key,
                    elicit_req.build_response(&InteractionResolution::Submitted {
                        selected_options: Vec::new(),
                        free_text: Some("wo/046".into()),
                    }),
                )
                .expect("reply elicitation")
        );

        let reply_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < reply_deadline {
            if received_replies.lock().unwrap().len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let replies = received_replies.lock().unwrap().clone();
        assert_eq!(replies.len(), 2, "both preserved server requests must receive wire replies");

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        let _ = server_thread.join();
    }

    #[test]
    fn v3_12_parse_plan_frame_and_update_steps_tool_fallback() {
        // 1. Standard ACP `sessionUpdate: "plan"` must parse into `AgySessionUpdate::Plan` (never `Other`)
        //    and MUST NOT be classified as a historical replay frame.
        let standard_raw = json!({
            "sessionUpdate": "plan",
            "entries": [
                { "content": "抓包核实", "status": "completed", "priority": "high" },
                { "content": "实现计划进度条", "status": "in_progress", "priority": "medium" },
                { "content": "回归全仓单测", "status": "pending", "priority": "low" }
            ]
        });
        let parsed = parse_session_update(&standard_raw).expect("parse standard plan");
        assert!(!parsed.is_historical_replay_frame());
        match parsed {
            AgySessionUpdate::Plan { entries } => {
                assert_eq!(entries.len(), 3);
                assert_eq!(entries[0].content, "抓包核实");
                assert_eq!(entries[0].status, AgyPlanStepStatus::Completed);
                assert_eq!(entries[0].priority.as_deref(), Some("high"));
                assert_eq!(entries[1].status, AgyPlanStepStatus::InProgress);
                assert_eq!(entries[2].status, AgyPlanStepStatus::Pending);
            }
            other => panic!("expected AgySessionUpdate::Plan, got {other:?}"),
        }

        // 2. Real `agy.EXE v1.5.30` wire capture: `update_steps` arrives as `tool_call` with `args.steps`
        //    using `done` / `in_progress` / `pending` / `skipped` / `failed`.
        let tool_raw = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_1825613581821790261",
            "name": "update_steps",
            "kind": "other",
            "title": "Run update_steps",
            "status": "completed",
            "args": {
                "steps": [
                    { "status": "done", "title": "步骤一：检查协议" },
                    { "status": "in_progress", "title": "步骤二：解析字段" },
                    { "status": "pending", "title": "步骤三：输出结论" },
                    { "status": "skipped", "title": "可选步骤" },
                    { "status": "failed", "title": "失败步骤" }
                ]
            }
        });
        let tool_update = match parse_session_update(&tool_raw).expect("parse update_steps tool") {
            AgySessionUpdate::ToolCall(tc) => tc,
            other => panic!("expected ToolCall, got {other:?}"),
        };
        assert!(is_agy_plan_tool_call(&tool_update));
        let entries =
            extract_agy_plan_from_tool_call(&tool_update).expect("extract update_steps plan");
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].content, "步骤一：检查协议");
        assert_eq!(entries[0].status, AgyPlanStepStatus::Completed);
        assert_eq!(entries[1].status, AgyPlanStepStatus::InProgress);
        assert_eq!(entries[2].status, AgyPlanStepStatus::Pending);
        assert_eq!(entries[3].status, AgyPlanStepStatus::Skipped);
        assert_eq!(entries[4].status, AgyPlanStepStatus::Failed);

        // Non-plan tool calls must never be hijacked.
        let normal_tool = AgyToolCallUpdate {
            tool_call_id: "call-cmd".into(),
            name: Some("run_command".into()),
            title: Some("Run cargo test".into()),
            kind: Some("execute".into()),
            status: Some("completed".into()),
            args: Some(json!({ "CommandLine": "cargo test" })),
            raw_output: None,
            content: Vec::new(),
            locations: Vec::new(),
        };
        assert!(!is_agy_plan_tool_call(&normal_tool));
        assert!(extract_agy_plan_from_tool_call(&normal_tool).is_none());
    }

    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_agy_acp_handshake_and_clean_job_exit() {
        let discovered = discover_agy_binary_detailed(None)
            .expect("local agy.EXE must be discovered on this Windows host");
        println!(
            "[LIVE-AGY-PROBE] discovered agy binary: {} (source={})",
            discovered.path.display(),
            discovered.source.as_str()
        );

        let cfg = AgyLaunchConfig::for_binary(discovered.path);
        let mut client = AgyClient::spawn(&cfg).expect("spawn real agy.EXE acp --stdio");
        let root_pid = client.root_pid().expect("root pid");
        let job = client.job().expect("Job Object handle");

        let init = client.initialize().expect("real agy ACP initialize");
        println!(
            "[LIVE-AGY-PROBE] initialize OK: protocolVersion={} agent={:?} version={:?} loadSession={} resumeSession={}",
            init.protocol_version,
            init.agent_name,
            init.agent_version,
            init.supports_load_session,
            init.supports_resume_session
        );
        assert_eq!(init.protocol_version, 1);

        let alive_before = job.alive_pids().expect("query active Job PIDs");
        let mut sampler = ProcessTreeSampler::new();
        let telemetry_active = sampler
            .sample(Some(root_pid), &alive_before)
            .expect("sample active agy process tree memory");
        println!(
            "[LIVE-AGY-PROBE] active Job PIDs={:?} | app_pws={:.2} MiB | agy_pws={:.2} MiB | other_children_pws={:.2} MiB | total={:.2} MiB | peak={:.2} MiB | skipped={}",
            telemetry_active.alive_child_pids,
            (telemetry_active.app_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.codex_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.other_children_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.total_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_active.peak_total_private_ws_bytes as f64) / (1024.0 * 1024.0),
            telemetry_active.skipped_pids
        );
        assert!(alive_before.contains(&root_pid));
        assert!(telemetry_active.codex_private_ws_bytes > 0);

        client
            .shutdown(Duration::from_secs(5))
            .expect("graceful/Job shutdown of real agy.EXE");
        let alive_after = job.alive_pids().expect("query post-shutdown Job PIDs");
        let telemetry_after = sampler
            .sample(None, &alive_after)
            .expect("sample post-shutdown process tree memory");
        println!(
            "[LIVE-AGY-PROBE] post-shutdown Job PIDs={:?} (count={}) | app_pws={:.2} MiB | peak_retained={:.2} MiB",
            alive_after,
            alive_after.len(),
            (telemetry_after.app_private_ws_bytes as f64) / (1024.0 * 1024.0),
            (telemetry_after.peak_total_private_ws_bytes as f64) / (1024.0 * 1024.0),
        );
        assert!(
            alive_after.is_empty(),
            "Job Object must have 0 alive child processes after shutdown, got {alive_after:?}"
        );
    }

    #[test]
    fn v3_10_parse_available_commands_update_and_non_replay_flag() {
        let frame = serde_json::json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "/plan", "description": "Enter plan mode", "input": { "hint": "[goal]" } },
                { "name": "compact", "description": "Compact context" },
                { "name": "PLAN", "description": "Duplicate case-insensitive" },
                { "name": "swarm", "description": "Multi-agent swarm" },
                { "name": "   ", "description": "Empty ignored" }
            ]
        });
        let update = parse_session_update(&frame).expect("must parse available_commands_update");
        assert!(
            !update.is_historical_replay_frame(),
            "AvailableCommands must NEVER be treated as a historical replay frame during session/load"
        );
        match update {
            AgySessionUpdate::AvailableCommands { commands } => {
                assert_eq!(commands.len(), 3);
                assert_eq!(commands[0].name, "plan");
                assert_eq!(commands[0].description, "Enter plan mode");
                assert_eq!(commands[0].input_hint.as_deref(), Some("[goal]"));
                assert_eq!(commands[1].name, "compact");
                assert_eq!(commands[2].name, "swarm");
                assert!(commands[2].is_folded_by_default());
                assert!(!commands[0].is_folded_by_default());
            }
            other => panic!("expected AgySessionUpdate::AvailableCommands, got {other:?}"),
        }
    }

    #[test]
    fn v3_19_agy_message_id_extraction_capabilities_and_session_fork_protocol() {
        use std::io::{BufRead, BufReader, Write};

        // 1. Parse `messageId` from `agent_message_chunk` / `user_message_chunk`.
        let chunk = serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": "acp-msg-101",
            "content": { "type": "text", "text": "hello fork" }
        });
        match parse_session_update(&chunk).expect("parsed agent_message_chunk") {
            AgySessionUpdate::AgentText { text, message_id } => {
                assert_eq!(text, "hello fork");
                assert_eq!(message_id.as_deref(), Some("acp-msg-101"));
            }
            other => panic!("unexpected update: {other:?}"),
        }

        // 2. Full ACP initialize + session/fork with messageId + unsupported method error.
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen_fork_params = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen_srv = Arc::clone(&seen_fork_params);

        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock", "version": "1.6.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "fork": {} }
                                }
                            }
                        }),
                    ),
                    "session/fork" => {
                        seen_srv.lock().unwrap().push(msg["params"].clone());
                        if msg["params"]["sessionId"] == "agy-unsupported" {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32601, "message": "Method not found: session/fork" }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": "agy-forked-88",
                                        "models": { "currentModelId": "gemini-4-neon", "availableModels": [] }
                                    }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let init = client.initialize().expect("initialize");
        assert_eq!(init.supports_fork_session, Some(true));

        let forked = client
            .session_fork("agy-src-1", "D:\\repo", Some("acp-msg-101"), &[])
            .expect("session/fork succeeds");
        assert_eq!(forked.session_id, "agy-forked-88");

        let err = client
            .session_fork("agy-unsupported", "D:\\repo", None, &[])
            .expect_err("method not found");
        assert!(is_agy_fork_unsupported_error(&err));

        let captured = seen_fork_params.lock().unwrap().clone();
        assert_eq!(captured[0]["sessionId"], "agy-src-1");
        assert_eq!(captured[0]["messageId"], "acp-msg-101");

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }

    #[test]
    fn wo061_agy_launch_config_omits_skip_permissions_by_default_and_adds_on_opt_in() {
        let cfg = AgyLaunchConfig::for_binary(PathBuf::from("agy.EXE"));
        assert_eq!(cfg.args, vec!["acp".to_string(), "--stdio".to_string()]);
        assert!(!cfg.has_skip_permissions());
        assert!(
            cfg.env
                .iter()
                .any(|(k, v)| k == AGY_CLI_DISABLE_AUTO_UPDATE_ENV && v == "true"),
            "default launch config must inject AGY_CLI_DISABLE_AUTO_UPDATE=true, got {:?}",
            cfg.env
        );
        let default_cmd = build_spawn_command(&cfg);
        let default_args: Vec<String> = default_cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(
            !default_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"),
            "default spawn command must NOT include --dangerously-skip-permissions, got {default_args:?}"
        );

        let opted_in = cfg.clone().with_skip_permissions(true);
        assert_eq!(
            opted_in.args,
            vec![
                "acp".to_string(),
                "--stdio".to_string(),
                "--dangerously-skip-permissions".to_string(),
            ]
        );
        assert!(opted_in.has_skip_permissions());
        let opted_cmd = build_spawn_command(&opted_in);
        let opted_args: Vec<String> = opted_cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(
            opted_args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions"),
            "opted-in spawn command must include --dangerously-skip-permissions, got {opted_args:?}"
        );

        let dedup = opted_in.clone().with_skip_permissions(true);
        assert_eq!(
            dedup
                .args
                .iter()
                .filter(|a| a.as_str() == "--dangerously-skip-permissions")
                .count(),
            1
        );
        let stripped = opted_in.with_skip_permissions(false);
        assert!(
            !stripped
                .args
                .iter()
                .any(|a| a == "--dangerously-skip-permissions")
        );
        assert!(!stripped.has_skip_permissions());
    }

    #[test]
    fn wo089_agy_windows_env_hygiene_dedup_and_probe_timeout() {
        // 1. Case-insensitive normalization strips alternate-case auto-update flags,
        //    injects canonical AGY_CLI_DISABLE_AUTO_UPDATE=true, and deduplicates case variants.
        let normalized = normalize_agy_launch_env(
            &[
                ("agy_cli_disable_auto_update".to_string(), "false".to_string()),
                ("Agy_Cli_Disable_Auto_Update".to_string(), "0".to_string()),
                ("CUSTOM_TOKEN".to_string(), "old".to_string()),
                ("custom_token".to_string(), "new".to_string()),
            ],
            true,
        );
        assert_eq!(
            normalized
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV))
                .collect::<Vec<_>>(),
            vec![&(
                AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
                "true".to_string()
            )],
            "canonical AGY_CLI_DISABLE_AUTO_UPDATE=true must not be shadowed by alternate-case keys"
        );
        assert_eq!(
            normalized
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("CUSTOM_TOKEN"))
                .collect::<Vec<_>>(),
            vec![&("custom_token".to_string(), "new".to_string())],
            "same-name case variants must be deduplicated (last-write-wins)"
        );

        // 2. Inherited Windows alternate-case collision cleanup drops colliding inherited keys
        //    and foreign CODEXHOST_* keys while preserving canonical uppercase and other vars.
        let mut cmd = Command::new("agy.EXE");
        let inherited = vec![
            (
                std::ffi::OsString::from("agy_cli_disable_auto_update"),
                std::ffi::OsString::from("false"),
            ),
            (
                std::ffi::OsString::from("KEEP_VAR"),
                std::ffi::OsString::from("ok"),
            ),
            (
                std::ffi::OsString::from("CODEXHOST_TOKEN"),
                std::ffi::OsString::from("strip-me"),
            ),
        ];
        apply_windows_case_variant_dedup(&mut cmd, &normalized, inherited);
        apply_sanitized_harness_env(&mut cmd, &normalized);
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(
            envs.iter().any(|(k, v)| k == AGY_CLI_DISABLE_AUTO_UPDATE_ENV
                && v.as_deref() == Some("true")),
            "expected canonical AGY_CLI_DISABLE_AUTO_UPDATE=true in command env: {envs:?}"
        );
        assert!(
            !envs.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV)
                    && k != AGY_CLI_DISABLE_AUTO_UPDATE_ENV
                    && v.is_some()
            }),
            "alternate-case inherited key must be removed: {envs:?}"
        );
        assert!(
            envs.iter()
                .any(|(k, v)| k == "KEEP_VAR" && v.as_deref() == Some("ok")),
            "unrelated inherited vars must be preserved: {envs:?}"
        );
        assert!(
            !envs
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("CODEXHOST_TOKEN") && v.is_some()),
            "CODEXHOST_* must remain stripped: {envs:?}"
        );

        // 3. Windows probe and initialize timeouts must be relaxed to >= 15s.
        assert!(agy_probe_timeout_for_platform(true) >= Duration::from_secs(15));
        assert_eq!(agy_probe_timeout_for_platform(false), Duration::from_secs(5));
        assert!(DEFAULT_INITIALIZE_TIMEOUT >= Duration::from_secs(15));
        #[cfg(windows)]
        assert!(DEFAULT_PROBE_TIMEOUT >= Duration::from_secs(15));
    }

    #[test]
    fn wo089_permission_request_selects_allow_once_then_allow_always() {
        let base = |options: Vec<AgyPermissionOption>| AgyPermissionRequest {
            request_id: json!(1),
            request_key: "k-1".into(),
            session_id: "s-1".into(),
            tool_call_id: None,
            tool_name: "run_command".into(),
            tool_title: None,
            tool_kind: Some("execute".into()),
            command: Some("echo hi".into()),
            cwd: None,
            description: None,
            diff_files: Vec::new(),
            options,
        };

        let prefer_once = base(vec![
            AgyPermissionOption {
                option_id: "always-1".into(),
                name: "Allow always".into(),
                kind: "allow_always".into(),
            },
            AgyPermissionOption {
                option_id: "once-1".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            },
        ]);
        assert_eq!(prefer_once.select_auto_allow_option_id(), Some("once-1"));

        let fallback_always = base(vec![
            AgyPermissionOption {
                option_id: "reject-1".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
            AgyPermissionOption {
                option_id: "always-1".into(),
                name: "Allow always".into(),
                kind: "allow_always".into(),
            },
        ]);
        assert_eq!(
            fallback_always.select_auto_allow_option_id(),
            Some("always-1")
        );

        let none_matching = base(vec![
            AgyPermissionOption {
                option_id: "session-1".into(),
                name: "Allow session".into(),
                kind: "allow_session".into(),
            },
            AgyPermissionOption {
                option_id: "reject-1".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
        ]);
        assert_eq!(none_matching.select_auto_allow_option_id(), None);
    }

    #[test]
    fn wo002_session_set_mode_skips_rpc_when_skip_permissions_not_in_acp_catalog_and_forwards_when_native()
    {
        use std::io::{BufRead, BufReader, Write};

        use crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS;

        // Case 1: ACP server only advertises the 4 native modes (`default`, `accept-edits`, `auto`, `plan`).
        // Selecting `dangerously-skip-permissions` MUST NOT send `session/set_mode` RPC and MUST succeed.
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let seen_set_modes = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_srv = Arc::clone(&seen_set_modes);

        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock", "version": "1.6.0" },
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-wo002-1",
                                "models": { "currentModelId": "gemini-4-neon", "availableModels": [] },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "accept-edits", "name": "Accept edits" },
                                        { "id": "auto", "name": "Auto" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                }
                            }
                        }),
                    ),
                    "session/set_mode" => {
                        let requested = msg["params"]["modeId"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        seen_srv.lock().unwrap().push(requested.clone());
                        if matches!(
                            requested.as_str(),
                            "default" | "accept-edits" | "auto" | "plan"
                        ) {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                            );
                        } else {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32602, "message": format!("unsupported modeId: {requested}") }
                                }),
                            );
                        }
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        client.initialize().expect("initialize");
        let open = client.session_new("D:\\repo", &[]).expect("session/new");
        assert_eq!(open.session_id, "agy-wo002-1");

        // Local `--dangerously-skip-permissions` must not hit ACP RPC when not in `availableModes`.
        client
            .session_set_mode(&open.session_id, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
            .expect("skip-permissions mode must succeed without ACP error");
        client
            .session_set_mode(&open.session_id, "--dangerously-skip-permissions")
            .expect("CLI-flag alias must also succeed without ACP error");
        assert!(
            seen_set_modes.lock().unwrap().is_empty(),
            "non-native dangerously-skip-permissions must not send session/set_mode RPC"
        );

        // Native modes and unsupported bogus modes still route to ACP as before.
        client
            .session_set_mode(&open.session_id, "plan")
            .expect("native plan mode succeeds");
        let bogus_err = client
            .session_set_mode(&open.session_id, "bogus-mode")
            .expect_err("bogus mode must still fail via ACP");
        assert_eq!(bogus_err.rpc_code, Some(-32602));
        assert_eq!(
            *seen_set_modes.lock().unwrap(),
            vec!["plan".to_string(), "bogus-mode".to_string()]
        );

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();

        // Case 2: If an ACP server natively advertises `dangerously-skip-permissions`, forward it.
        let (c2s_read2, c2s_write2) = std::io::pipe().unwrap();
        let (s2c_read2, s2c_write2) = std::io::pipe().unwrap();
        let seen_native = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_native_srv = Arc::clone(&seen_native);

        let srv2 = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read2);
            let mut w = s2c_write2;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "agy-mock-native", "version": "1.7.0" },
                                "agentCapabilities": { "loadSession": true }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-wo002-native",
                                "models": { "currentModelId": "gemini-4-neon", "availableModels": [] },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "dangerously-skip-permissions", "name": "Skip permissions" }
                                    ]
                                }
                            }
                        }),
                    ),
                    "session/set_mode" => {
                        seen_native_srv
                            .lock()
                            .unwrap()
                            .push(msg["params"]["modeId"].as_str().unwrap_or("").to_string());
                        send(
                            &mut w,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client2 = AgyClient::from_io(s2c_read2, c2s_write2);
        client2.initialize().expect("initialize2");
        let open2 = client2.session_new("D:\\repo", &[]).expect("session/new2");
        client2
            .session_set_mode(&open2.session_id, "--dangerously-skip-permissions")
            .expect("native dangerously-skip-permissions succeeds");
        assert_eq!(
            *seen_native.lock().unwrap(),
            vec![AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string()]
        );

        let _ = client2.shutdown(Duration::from_secs(2));
        let _ = srv2.join();
    }

    fn apply_unified_diff_to_lines(old_lines: &[String], parsed: &UnifiedDiffFile) -> Vec<String> {
        let mut result = Vec::new();
        let mut cursor_old_1based = 1usize;

        for hunk in &parsed.hunks {
            let hunk_start_old = hunk
                .lines
                .iter()
                .find_map(|line| line.old_line.map(|n| n as usize))
                .unwrap_or(cursor_old_1based);

            while cursor_old_1based < hunk_start_old {
                result.push(old_lines[cursor_old_1based - 1].clone());
                cursor_old_1based += 1;
            }

            for line in &hunk.lines {
                match line.kind {
                    crate::model::DiffLineKind::Context => {
                        assert_eq!(
                            old_lines[cursor_old_1based - 1], line.content,
                            "context line must match old file at line {cursor_old_1based}"
                        );
                        result.push(line.content.clone());
                        cursor_old_1based += 1;
                    }
                    crate::model::DiffLineKind::Removed => {
                        assert_eq!(
                            old_lines[cursor_old_1based - 1], line.content,
                            "removed line must match old file at line {cursor_old_1based}"
                        );
                        cursor_old_1based += 1;
                    }
                    crate::model::DiffLineKind::Added => {
                        result.push(line.content.clone());
                    }
                }
            }
        }

        while cursor_old_1based <= old_lines.len() {
            result.push(old_lines[cursor_old_1based - 1].clone());
            cursor_old_1based += 1;
        }
        result
    }

    #[test]
    fn wo011_unified_diff_head_and_tail_edits_emit_two_small_hunks() {
        let mut old_lines: Vec<String> = (0..1002).map(|i| format!("line-{i:04}")).collect();
        let mut new_lines = old_lines.clone();
        old_lines[0] = "head-old".to_string();
        new_lines[0] = "head-new".to_string();
        old_lines[1001] = "tail-old".to_string();
        new_lines[1001] = "tail-new".to_string();

        let old_text = old_lines.join("\n");
        let new_text = new_lines.join("\n");

        let unified = build_unified_diff(&old_text, &new_text);
        let parsed = UnifiedDiffFile::from_unified_diff("src/huge.rs", &unified, true);

        assert_eq!(parsed.hunks.len(), 2, "head+tail edit should yield 2 hunks");
        assert_eq!(parsed.additions, 2);
        assert_eq!(parsed.deletions, 2);
        assert_eq!(parsed.hunks[0].header, "@@ -1,4 +1,4 @@");
        assert_eq!(parsed.hunks[1].header, "@@ -999,4 +999,4 @@");
        assert_eq!(apply_unified_diff_to_lines(&old_lines, &parsed), new_lines);
    }

    #[test]
    fn wo011_unified_diff_normalizes_crlf_and_cr_without_false_changes() {
        let lf = "alpha\nbeta\ngamma\n";
        let crlf = "alpha\r\nbeta\r\ngamma\r\n";
        let cr = "alpha\rbeta\rgamma\r";

        assert!(build_unified_diff(lf, crlf).is_empty());
        assert!(build_unified_diff(crlf, lf).is_empty());
        assert!(build_unified_diff(lf, cr).is_empty());

        let extracted = extract_acp_diff_files(
            &[json!({
                "type": "diff",
                "path": "src/crlf.rs",
                "oldText": crlf,
                "newText": lf,
            })],
            true,
            true,
        );
        assert!(
            extracted.is_empty(),
            "CRLF-only difference must not create a false diff file entry"
        );

        let crlf_edited = "alpha\r\nbeta-changed\r\ngamma\r\n";
        let unified = build_unified_diff(lf, crlf_edited);
        let parsed = UnifiedDiffFile::from_unified_diff("src/crlf.rs", &unified, true);
        assert_eq!(parsed.hunks.len(), 1);
        assert_eq!(parsed.additions, 1);
        assert_eq!(parsed.deletions, 1);
    }

    #[test]
    fn wo011_unified_diff_merges_overlapping_and_adjacent_hunks() {
        let base: Vec<String> = (1..=20).map(|i| format!("row-{i}")).collect();

        // 6 unchanged lines between line 1 and line 8 -> windows [0..5] and [5..13] touch -> 1 hunk.
        let mut merged_new = base.clone();
        merged_new[0] = "row-1-mod".to_string();
        merged_new[7] = "row-8-mod".to_string();
        let merged_diff = build_unified_diff(&base.join("\n"), &merged_new.join("\n"));
        let merged = UnifiedDiffFile::from_unified_diff("src/merge.rs", &merged_diff, true);
        assert_eq!(merged.hunks.len(), 1);
        assert_eq!(merged.additions, 2);
        assert_eq!(merged.deletions, 2);
        assert_eq!(apply_unified_diff_to_lines(&base, &merged), merged_new);

        // 7 unchanged lines between line 1 and line 9 -> windows [0..5] and [6..14] stay separate -> 2 hunks.
        let mut split_new = base.clone();
        split_new[0] = "row-1-mod".to_string();
        split_new[8] = "row-9-mod".to_string();
        let split_diff = build_unified_diff(&base.join("\n"), &split_new.join("\n"));
        let split = UnifiedDiffFile::from_unified_diff("src/split.rs", &split_diff, true);
        assert_eq!(split.hunks.len(), 2);
        assert_eq!(split.additions, 2);
        assert_eq!(split.deletions, 2);
        assert_eq!(apply_unified_diff_to_lines(&base, &split), split_new);
    }

    #[test]
    fn wo011_unified_diff_handles_add_delete_identical_and_large_fallback() {
        // Pure addition (empty -> non-empty)
        let added_raw = build_unified_diff("", "one\ntwo\nthree\n");
        let added = UnifiedDiffFile::from_unified_diff("src/new.rs", &added_raw, true);
        assert_eq!(added.hunks.len(), 1);
        assert_eq!(added.hunks[0].header, "@@ -0,0 +1,3 @@");
        assert_eq!(added.additions, 3);
        assert_eq!(added.deletions, 0);
        assert_eq!(
            apply_unified_diff_to_lines(&[], &added),
            vec!["one".to_string(), "two".to_string(), "three".to_string()]
        );

        // Pure deletion (non-empty -> empty)
        let deleted_raw = build_unified_diff("one\ntwo\nthree\n", "");
        let deleted = UnifiedDiffFile::from_unified_diff("src/old.rs", &deleted_raw, true);
        assert_eq!(deleted.hunks.len(), 1);
        assert_eq!(deleted.hunks[0].header, "@@ -1,3 +0,0 @@");
        assert_eq!(deleted.additions, 0);
        assert_eq!(deleted.deletions, 3);
        assert!(
            apply_unified_diff_to_lines(
                &["one".to_string(), "two".to_string(), "three".to_string()],
                &deleted
            )
            .is_empty()
        );

        // Identical files (including empty == empty)
        assert!(build_unified_diff("", "").is_empty());
        assert!(build_unified_diff("same\nfile\n", "same\nfile\n").is_empty());

        // Pathological rewrite exceeding MYERS_MAX_EDIT_DISTANCE degrades cleanly and reconstructs exact output.
        let mut old_big = vec!["keep-top".to_string()];
        old_big.extend((0..1200).map(|i| format!("old-unique-{i}")));
        old_big.push("keep-bottom".to_string());

        let mut new_big = vec!["keep-top".to_string()];
        new_big.extend((0..1200).map(|i| format!("new-unique-{i}")));
        new_big.push("keep-bottom".to_string());

        let fallback_raw = build_unified_diff(&old_big.join("\n"), &new_big.join("\n"));
        let fallback = UnifiedDiffFile::from_unified_diff("src/rewrite.rs", &fallback_raw, true);
        assert_eq!(fallback.hunks.len(), 1);
        assert_eq!(fallback.additions, 1200);
        assert_eq!(fallback.deletions, 1200);
        assert_eq!(apply_unified_diff_to_lines(&old_big, &fallback), new_big);
    }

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

    #[test]
    fn wo175_model_family_classification_gemini_claude_other_and_none() {
        for model in [
            "gemini-4-neon",
            "GEMINI-4-CARBON",
            "google/Gemini-3-Flash",
            "  gemini-2.5-pro  ",
        ] {
            assert_eq!(
                agy_model_family_for_model(Some(model)),
                AgyModelFamily::Gemini,
                "expected Gemini family for {model:?}"
            );
        }

        for model in [
            "claude-sonnet-4-5",
            "CLAUDE-OPUS-4-6",
            "anthropic/Claude-3.7-Sonnet",
            "  claude-haiku  ",
        ] {
            assert_eq!(
                agy_model_family_for_model(Some(model)),
                AgyModelFamily::Claude,
                "expected Claude family for {model:?}"
            );
        }

        for model in [Some("gpt-5.4"), Some("o3-mini"), Some(""), Some("   "), None] {
            assert_eq!(
                agy_model_family_for_model(model),
                AgyModelFamily::Other,
                "expected Other family for {model:?}"
            );
        }
    }

    #[test]
    fn wo175_resolve_additional_dirs_with_paths_and_env_override() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "p4d-wo175-rules-dir-{}-{nanos}",
            std::process::id()
        ));
        let fake_home = root.join("home");
        let default_gemini_dir = fake_home.join(".p4d-rules").join("gemini");
        let override_dir = root.join("custom-gemini-rules");
        let missing_dir = root.join("does-not-exist");
        let file_not_dir = root.join("not-a-dir.txt");

        std::fs::create_dir_all(&default_gemini_dir).expect("create default gemini rules dir");
        std::fs::create_dir_all(&override_dir).expect("create override gemini rules dir");
        std::fs::write(&file_not_dir, "plain file").expect("create regular file");

        let default_str = default_gemini_dir.to_string_lossy().into_owned();
        let override_str = override_dir.to_string_lossy().into_owned();

        // 1. Default `<HOME>/.p4d-rules/gemini` returned only for Gemini when directory exists.
        assert_eq!(
            resolve_agy_additional_dirs_for_model_with_paths(
                Some("gemini-4-neon"),
                None,
                Some(&fake_home),
            ),
            vec![default_str.clone()]
        );
        assert!(
            resolve_agy_additional_dirs_for_model_with_paths(
                Some("gemini-4-neon"),
                None,
                Some(&missing_dir),
            )
            .is_empty()
        );

        // 2. Explicit override takes precedence and does NOT fall back when nonexistent or file.
        assert_eq!(
            resolve_agy_additional_dirs_for_model_with_paths(
                Some("GEMINI-4-CARBON"),
                Some(&override_dir),
                Some(&fake_home),
            ),
            vec![override_str.clone()]
        );
        assert!(
            resolve_agy_additional_dirs_for_model_with_paths(
                Some("gemini-4-neon"),
                Some(&missing_dir),
                Some(&fake_home),
            )
            .is_empty()
        );
        assert!(
            resolve_agy_additional_dirs_for_model_with_paths(
                Some("gemini-4-neon"),
                Some(&file_not_dir),
                Some(&fake_home),
            )
            .is_empty()
        );

        // 3. Claude, Other, empty, and None NEVER return rules dirs even when dirs exist.
        for non_gemini in [
            Some("claude-sonnet-4-5"),
            Some("CLAUDE-OPUS-4-6"),
            Some("gpt-5.4"),
            Some(""),
            Some("   "),
            None,
        ] {
            assert!(
                resolve_agy_additional_dirs_for_model_with_paths(
                    non_gemini,
                    Some(&override_dir),
                    Some(&fake_home),
                )
                .is_empty(),
                "non-Gemini model {non_gemini:?} must never receive rules dirs"
            );
        }

        // 4. Environment variable `P4D_AGY_GEMINI_RULES_DIR` override behavior.
        let _env_lock = AGY_RULES_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let _guard = ScopedAgyRulesDirEnv::set(Some(override_dir.as_os_str()));
            assert_eq!(
                resolve_agy_additional_dirs_for_model(Some("gemini-4-neon")),
                vec![override_str]
            );
            assert!(resolve_agy_additional_dirs_for_model(Some("claude-sonnet-4-5")).is_empty());
            assert!(resolve_agy_additional_dirs_for_model(Some("gpt-5.4")).is_empty());
            assert!(resolve_agy_additional_dirs_for_model(None).is_empty());
        }
        {
            let _guard = ScopedAgyRulesDirEnv::set(Some(missing_dir.as_os_str()));
            assert!(resolve_agy_additional_dirs_for_model(Some("gemini-4-neon")).is_empty());
        }
        {
            let _guard = ScopedAgyRulesDirEnv::set(Some(file_not_dir.as_os_str()));
            assert!(resolve_agy_additional_dirs_for_model(Some("gemini-4-neon")).is_empty());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo175_model_switch_crosses_family_predicate() {
        // Same-family switches reuse native session.
        assert!(!agy_model_switch_crosses_family(
            Some("gemini-4-neon"),
            Some("gemini-4-carbon"),
        ));
        assert!(!agy_model_switch_crosses_family(
            Some("GEMINI-4-NEON"),
            Some("google/gemini-3-flash"),
        ));
        assert!(!agy_model_switch_crosses_family(
            Some("claude-sonnet-4-5"),
            Some("claude-opus-4-6"),
        ));
        assert!(!agy_model_switch_crosses_family(
            Some("gpt-5.4"),
            Some("o3-mini"),
        ));

        // Cross-family switches require clean native session reset.
        assert!(agy_model_switch_crosses_family(
            Some("gemini-4-neon"),
            Some("claude-sonnet-4-5"),
        ));
        assert!(agy_model_switch_crosses_family(
            Some("claude-sonnet-4-5"),
            Some("gemini-4-neon"),
        ));
        assert!(agy_model_switch_crosses_family(
            Some("gemini-4-neon"),
            Some("gpt-5.4"),
        ));
        assert!(agy_model_switch_crosses_family(
            Some("gpt-5.4"),
            Some("gemini-4-neon"),
        ));
        assert!(agy_model_switch_crosses_family(
            Some("claude-sonnet-4-5"),
            Some("gpt-5.4"),
        ));
        assert!(agy_model_switch_crosses_family(
            None,
            Some("gemini-4-neon"),
        ));
        assert!(agy_model_switch_crosses_family(
            None,
            Some("claude-sonnet-4-5"),
        ));

        // Unset / blank target model does not trigger cross-family reset.
        assert!(!agy_model_switch_crosses_family(
            Some("gemini-4-neon"),
            None,
        ));
        assert!(!agy_model_switch_crosses_family(
            Some("gemini-4-neon"),
            Some("   "),
        ));
        assert!(!agy_model_switch_crosses_family(None, None));
    }

    #[test]
    fn wo175_acp_open_load_fork_additional_dirs_without_system_prompt() {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
        let recorded: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_srv = Arc::clone(&recorded);

        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let msg: Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("").to_string();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let id = msg.get("id").cloned();
                recorded_srv
                    .lock()
                    .unwrap()
                    .push((method.clone(), params));
                match method.as_str() {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "sessionId": "agy-wire-new" }
                        }),
                    ),
                    "session/load" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {}
                        }),
                    ),
                    "session/fork" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "sessionId": "agy-wire-fork" }
                        }),
                    ),
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        client.initialize().expect("initialize");

        let gemini_dirs = vec!["C:\\rules\\gemini".to_string()];
        client
            .session_new("C:\\repo", &gemini_dirs)
            .expect("gemini session/new");
        client
            .session_load("agy-wire-new", "C:\\repo", &gemini_dirs)
            .expect("gemini session/load");
        client
            .session_fork("agy-wire-new", "C:\\repo", Some("msg-1"), &gemini_dirs)
            .expect("gemini session/fork");

        client.session_new("C:\\repo", &[]).expect("claude session/new");
        client
            .session_load("agy-wire-new", "C:\\repo", &[])
            .expect("claude session/load");
        client
            .session_fork("agy-wire-new", "C:\\repo", None, &[])
            .expect("claude session/fork");

        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();

        let calls = recorded.lock().unwrap();
        let open_calls: Vec<&(String, Value)> = calls
            .iter()
            .filter(|(m, _)| matches!(m.as_str(), "session/new" | "session/load" | "session/fork"))
            .collect();
        assert_eq!(open_calls.len(), 6);

        for (method, params) in &open_calls[..3] {
            assert_eq!(
                params.get("additionalDirectories"),
                Some(&json!(["C:\\rules\\gemini"])),
                "Gemini {method} must send additionalDirectories"
            );
            assert!(
                params.get("_meta").is_none()
                    && !params.to_string().contains("systemPrompt")
                    && !params.to_string().contains("system_prompt"),
                "Gemini {method} must never inject systemPrompt"
            );
        }

        for (method, params) in &open_calls[3..] {
            assert!(
                params.get("additionalDirectories").is_none(),
                "Claude {method} must omit additionalDirectories"
            );
            assert!(
                params.get("_meta").is_none()
                    && !params.to_string().contains("systemPrompt")
                    && !params.to_string().contains("system_prompt"),
                "Claude {method} must never inject systemPrompt"
            );
        }
    }

    #[test]
    fn wo204_acp_harness_profile_values_for_agy_and_opencode() {
        use crate::harness::acp_profile::{
            AGY_ACP_PROFILE, AcpHarnessProfile, OPENCODE_ACP_PROFILE,
        };

        let agy = AcpHarnessProfile::for_harness(HarnessKind::Agy).expect("agy profile");
        assert_eq!(agy, &AGY_ACP_PROFILE);
        assert_eq!(agy.kind, HarnessKind::Agy);
        assert_eq!(agy.acp_args, &["acp", "--stdio"]);
        assert_eq!(agy.extra_env, &[(AGY_CLI_DISABLE_AUTO_UPDATE_ENV, "true")]);
        assert!(agy.supports_agy_background_observer);
        assert!(agy.supports_agy_gemini_rules);
        assert!(agy.supports_agy_quota_banner);
        assert!(agy.diff_null_old_text_is_new_file);
        assert!(!agy.normalize_opencode_raw_output);
        assert_eq!(agy.default_interaction_mode, Some("default"));

        let oc = AcpHarnessProfile::for_harness(HarnessKind::OpenCode).expect("opencode profile");
        assert_eq!(oc, &OPENCODE_ACP_PROFILE);
        assert_eq!(oc.kind, HarnessKind::OpenCode);
        assert_eq!(oc.acp_args, &["acp"]);
        assert!(oc.extra_env.contains(&("OPENCODE_CLIENT", "acp")));
        assert!(
            oc.extra_env
                .contains(&("OPENCODE_ENABLE_QUESTION_TOOL", "false"))
        );
        assert!(!oc.supports_agy_background_observer);
        assert!(!oc.supports_agy_gemini_rules);
        assert!(!oc.supports_agy_quota_banner);
        assert!(oc.diff_null_old_text_is_new_file);
        assert!(oc.normalize_opencode_raw_output);
        assert_eq!(oc.default_interaction_mode, Some("build"));

        assert!(AcpHarnessProfile::for_harness(HarnessKind::Codex).is_none());
        assert!(AcpHarnessProfile::for_harness(HarnessKind::Pi).is_none());
    }

    #[test]
    fn wo204_normalize_opencode_tool_raw_output_maps_without_clobbering() {
        use crate::harness::acp_profile::normalize_opencode_tool_raw_output;

        // 1. Maps top-level `output` -> `stdout` and `metadata.exit` -> `exitCode`.
        let mut from_top = json!({
            "output": "hello from top\n",
            "metadata": {
                "exit": 0,
                "output": "fallback metadata output"
            }
        });
        normalize_opencode_tool_raw_output(&mut from_top);
        assert_eq!(
            from_top.get("stdout").and_then(Value::as_str),
            Some("hello from top\n")
        );
        assert_eq!(from_top.get("exitCode").and_then(Value::as_i64), Some(0));

        // 2. Falls back to `metadata.output` when top-level `output` is missing.
        let mut from_meta = json!({
            "metadata": {
                "exit": 2,
                "output": "stderr or stdout in metadata"
            }
        });
        normalize_opencode_tool_raw_output(&mut from_meta);
        assert_eq!(
            from_meta.get("stdout").and_then(Value::as_str),
            Some("stderr or stdout in metadata")
        );
        assert_eq!(from_meta.get("exitCode").and_then(Value::as_i64), Some(2));

        // 3. Never clobbers existing `stdout` or `exitCode` / `exit_code`.
        let mut existing_camel = json!({
            "stdout": "original stdout",
            "exitCode": 7,
            "output": "must not overwrite",
            "metadata": {
                "exit": 0,
                "output": "must not overwrite"
            }
        });
        normalize_opencode_tool_raw_output(&mut existing_camel);
        assert_eq!(
            existing_camel.get("stdout").and_then(Value::as_str),
            Some("original stdout")
        );
        assert_eq!(
            existing_camel.get("exitCode").and_then(Value::as_i64),
            Some(7)
        );

        let mut existing_snake = json!({
            "stdout": "keep snake",
            "exit_code": 13,
            "metadata": { "exit": 0, "output": "ignored" }
        });
        normalize_opencode_tool_raw_output(&mut existing_snake);
        assert!(existing_snake.get("exitCode").is_none());
        assert_eq!(
            existing_snake.get("exit_code").and_then(Value::as_i64),
            Some(13)
        );

        // 4. Verify `parse_session_update_with_options` gates normalization on OpenCode dialect flag
        //    so Agy single-field rawOutput payloads remain untouched (protecting Agy M5-01).
        let raw_update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-oc-1",
            "title": "bash",
            "kind": "execute",
            "status": "completed",
            "rawOutput": {
                "output": "P4D_OK\n",
                "metadata": { "exit": 0, "output": "P4D_OK\n" }
            }
        });
        let oc_parsed = parse_session_update_with_options(&raw_update, true).expect("oc update");
        let AgySessionUpdate::ToolUpdate(oc_tool) = oc_parsed else {
            panic!("expected ToolUpdate");
        };
        assert_eq!(
            oc_tool
                .raw_output
                .as_ref()
                .and_then(|v| v.get("stdout"))
                .and_then(Value::as_str),
            Some("P4D_OK\n")
        );
        assert_eq!(
            oc_tool
                .raw_output
                .as_ref()
                .and_then(|v| v.get("exitCode"))
                .and_then(Value::as_i64),
            Some(0)
        );

        let agy_parsed = parse_session_update_with_options(&raw_update, false).expect("agy update");
        let AgySessionUpdate::ToolUpdate(agy_tool) = agy_parsed else {
            panic!("expected ToolUpdate");
        };
        assert!(
            agy_tool
                .raw_output
                .as_ref()
                .and_then(|v| v.get("stdout"))
                .is_none(),
            "non-OpenCode profile must not mutate rawOutput"
        );
    }

    #[test]
    fn wo204_parse_session_open_result_opencode_1_19_config_options() {
        // Real verified OpenCode 1.19.0 `session/new` response shape:
        // top-level `models` and `modes` are omitted/null; `configOptions` carries both.
        let opencode_response = json!({
            "sessionId": "ses_oc_119_live",
            "configOptions": [
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": "magpie/group/deepseek-flash",
                    "options": [
                        {
                            "value": "magpie/group/deepseek-flash",
                            "name": "DeepSeek Flash",
                            "description": "Magpie DeepSeek Flash"
                        },
                        {
                            "value": "opencode/big-pickle",
                            "name": "Big Pickle"
                        }
                    ]
                },
                {
                    "id": "mode",
                    "name": "Mode",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "build",
                    "options": [
                        { "value": "build", "name": "Build", "description": "Default mode" },
                        { "value": "plan", "name": "Plan", "description": "Read-only planning" }
                    ]
                }
            ]
        });

        let parsed = parse_session_open_result(opencode_response, None).expect("parse OpenCode");
        assert_eq!(parsed.session_id, "ses_oc_119_live");
        assert_eq!(
            parsed.current_model_id.as_deref(),
            Some("magpie/group/deepseek-flash")
        );
        assert_eq!(parsed.available_models.len(), 2);
        assert_eq!(
            parsed.available_models[0].model_id,
            "magpie/group/deepseek-flash"
        );
        assert_eq!(parsed.available_models[0].name, "DeepSeek Flash");
        assert_eq!(parsed.available_models[1].model_id, "opencode/big-pickle");

        let modes = parsed.modes.as_ref().expect("modes from configOptions");
        assert_eq!(modes.current_mode_id.as_deref(), Some("build"));
        assert_eq!(modes.available_modes.len(), 2);
        assert_eq!(modes.available_modes[0].id, "build");
        assert_eq!(modes.available_modes[1].id, "plan");

        let (catalog, _levels, cur_model, _cur_thinking) = project_acp_config_options(
            HarnessKind::OpenCode,
            &parsed.config_options,
            &parsed.available_models,
            parsed.current_model_id.as_deref(),
        );
        assert_eq!(cur_model.as_deref(), Some("magpie/group/deepseek-flash"));
        assert_eq!(catalog.len(), 2);
        assert!(catalog.iter().all(|m| m.harness == HarnessKind::OpenCode));

        // Verify Agy top-level `models` format remains 100% intact.
        let agy_response = json!({
            "sessionId": "agy-sess-1",
            "models": {
                "currentModelId": "gemini-3-pro",
                "availableModels": [
                    { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" }
                ]
            },
            "modes": {
                "currentModeId": "default",
                "availableModes": [
                    { "id": "default", "name": "Default" }
                ]
            }
        });
        let agy_parsed = parse_session_open_result(agy_response, None).expect("parse Agy");
        assert_eq!(agy_parsed.current_model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(agy_parsed.available_models.len(), 1);
        assert_eq!(
            agy_parsed
                .modes
                .as_ref()
                .and_then(|m| m.current_mode_id.as_deref()),
            Some("default")
        );
    }

    #[test]
    fn wo204_discover_opencode_binary_precedence_and_windows_cmd_launch_config() {
        use crate::process::discovery::{OpenCodeBinarySource, discover_opencode_with_inputs};

        let root = std::env::temp_dir().join(format!(
            "p4d-wo204-opencode-disc-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let override_dir = root.join("override");
        let env_dir = root.join("env");
        let path_dir = root.join("path");
        let appdata_dir = root.join("appdata");
        let npm_dir = appdata_dir.join("npm");
        let profile_dir = root.join("home");
        let local_bin_dir = profile_dir.join(".local").join("bin");
        let opencode_bin_dir = profile_dir.join(".opencode").join("bin");
        for d in [
            &override_dir,
            &env_dir,
            &path_dir,
            &npm_dir,
            &local_bin_dir,
            &opencode_bin_dir,
        ] {
            std::fs::create_dir_all(d).unwrap();
        }

        let bin_name = if cfg!(windows) {
            "opencode.cmd"
        } else {
            "opencode"
        };
        let make_bin = |dir: &std::path::Path| -> PathBuf {
            let p = dir.join(bin_name);
            std::fs::write(&p, "@echo off\r\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
            p
        };

        let b_override = make_bin(&override_dir);
        let b_env = make_bin(&env_dir);
        let b_path = make_bin(&path_dir);
        let b_npm = make_bin(&npm_dir);
        let b_local = make_bin(&local_bin_dir);
        let b_oc_bin = make_bin(&opencode_bin_dir);
        let path_os = path_dir.as_os_str();

        // 1. Explicit override wins over all.
        let r1 = discover_opencode_with_inputs(
            Some(&b_override),
            Some(&b_env),
            Some(path_os),
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r1.source, OpenCodeBinarySource::ExplicitOverride);
        assert_eq!(r1.path, b_override);

        // 2. WORKBENCH_OPENCODE_PATH wins over PATH / npm / home bins.
        let r2 = discover_opencode_with_inputs(
            None,
            Some(&b_env),
            Some(path_os),
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r2.source, OpenCodeBinarySource::EnvOverride);
        assert_eq!(r2.path, b_env);

        // 3. PATH wins over npm / home bins.
        let r3 = discover_opencode_with_inputs(
            None,
            None,
            Some(path_os),
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r3.source, OpenCodeBinarySource::PathLookup);
        assert_eq!(r3.path, b_path);

        // 4. %APPDATA%\npm wins over ~/.local/bin and ~/.opencode/bin.
        let r4 = discover_opencode_with_inputs(
            None,
            None,
            None,
            Some(&appdata_dir),
            Some(&profile_dir),
        )
        .unwrap();
        assert_eq!(r4.source, OpenCodeBinarySource::AppDataNpm);
        assert_eq!(r4.path, b_npm);

        // 5. ~/.local/bin wins over ~/.opencode/bin.
        let r5 = discover_opencode_with_inputs(None, None, None, None, Some(&profile_dir)).unwrap();
        assert_eq!(r5.source, OpenCodeBinarySource::UserLocalBin);
        assert_eq!(r5.path, b_local);

        // 6. ~/.opencode/bin fallback when ~/.local/bin is absent.
        let _ = std::fs::remove_file(&b_local);
        let r6 = discover_opencode_with_inputs(None, None, None, None, Some(&profile_dir)).unwrap();
        assert_eq!(r6.source, OpenCodeBinarySource::UserOpenCodeBin);
        assert_eq!(r6.path, b_oc_bin);

        assert!(discover_opencode_with_inputs(None, None, None, None, None).is_none());
        let _ = std::fs::remove_dir_all(&root);

        // Launch config + Windows .cmd shim check.
        let shim_path = PathBuf::from(r"C:\nvm4w\nodejs\opencode.cmd");
        let cfg = AgyLaunchConfig::for_harness(HarnessKind::OpenCode, shim_path.clone());
        assert_eq!(cfg.harness, HarnessKind::OpenCode);
        assert_eq!(cfg.program, shim_path);
        assert_eq!(cfg.args, vec!["acp".to_string()]);
        assert!(
            cfg.env
                .iter()
                .any(|(k, v)| k == "OPENCODE_CLIENT" && v == "acp")
        );
        assert!(
            cfg.env
                .iter()
                .any(|(k, v)| k == "OPENCODE_ENABLE_QUESTION_TOOL" && v == "false")
        );

        #[cfg(windows)]
        {
            let cmd = build_spawn_command(&cfg);
            assert!(
                cmd.get_program()
                    .to_string_lossy()
                    .eq_ignore_ascii_case("cmd.exe"),
                "Windows .cmd shim must launch via cmd.exe, got {:?}",
                cmd.get_program()
            );
            let args: Vec<String> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().to_string())
                .collect();
            assert_eq!(
                args,
                vec!["/d", "/v:off", "/c", r"C:\nvm4w\nodejs\opencode.cmd", "acp"]
            );
        }
    }

    #[test]
    fn wo204_harness_kind_opencode_roundtrip() {
        use crate::harness::acp_profile::parse_opencode_models_cli_output;
        use crate::model::{display_harness_name, short_harness_badge};

        assert_eq!(HarnessKind::OpenCode.label(), "OpenCode");
        assert_eq!(HarnessKind::OpenCode.code(), "opencode");
        assert_eq!(
            HarnessKind::from_code("opencode"),
            Some(HarnessKind::OpenCode)
        );
        assert_eq!(
            HarnessKind::from_code("opencode2"),
            Some(HarnessKind::OpenCode)
        );
        assert_eq!(
            HarnessKind::from_code("OpenCode"),
            Some(HarnessKind::OpenCode)
        );
        assert_eq!(display_harness_name(HarnessKind::OpenCode), "OpenCode");
        assert_eq!(short_harness_badge(HarnessKind::OpenCode), "OpenCode");

        assert!(HarnessKind::Agy.is_acp());
        assert!(HarnessKind::OpenCode.is_acp());
        assert!(!HarnessKind::Codex.is_acp());
        assert!(!HarnessKind::Pi.is_acp());

        assert!(HarnessKind::Agy.is_agy_native());
        assert!(!HarnessKind::OpenCode.is_agy_native());
        assert!(!HarnessKind::Codex.is_agy_native());
        assert!(!HarnessKind::Pi.is_agy_native());

        let parsed = parse_opencode_models_cli_output(
            "\n# comment\nopencode/big-pickle\nmagpie/group/deepseek-flash\nopencode/big-pickle\ninvalid line with spaces\nno-slash\n",
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "opencode/big-pickle");
        assert_eq!(parsed[0].harness, HarnessKind::OpenCode);
        assert_eq!(parsed[1].id, "magpie/group/deepseek-flash");
        assert_eq!(parsed[1].harness, HarnessKind::OpenCode);
    }

    #[test]
    fn wo204_opencode_mock_acp_mode_fallback_and_tool_normalization() {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, mut s2c_write) = std::io::pipe().expect("s2c pipe");

        let srv = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(line.trim()).unwrap();
                let id = req.get("id").cloned();
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "initialize" => send(
                        &mut s2c_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "OpenCode", "version": "1.19.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "promptCapabilities": { "image": true }
                                }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &mut s2c_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "ses_oc_mock",
                                "configOptions": [
                                    {
                                        "id": "model",
                                        "category": "model",
                                        "currentValue": "magpie/group/deepseek-flash",
                                        "options": [
                                            { "value": "magpie/group/deepseek-flash", "name": "DeepSeek Flash" }
                                        ]
                                    },
                                    {
                                        "id": "mode",
                                        "category": "mode",
                                        "currentValue": "build",
                                        "options": [
                                            { "value": "build", "name": "Build" },
                                            { "value": "plan", "name": "Plan" }
                                        ]
                                    }
                                ]
                            }
                        }),
                    ),
                    "session/set_mode" => send(
                        &mut s2c_write,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "error": { "code": -32601, "message": "Method not found" }
                        }),
                    ),
                    "session/set_config_option" => {
                        let params = req.get("params").unwrap();
                        assert_eq!(params.get("configId").and_then(Value::as_str), Some("mode"));
                        assert_eq!(params.get("value").and_then(Value::as_str), Some("plan"));
                        send(
                            &mut s2c_write,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "configOptions": [
                                        {
                                            "id": "mode",
                                            "category": "mode",
                                            "currentValue": "plan",
                                            "options": [
                                                { "value": "build", "name": "Build" },
                                                { "value": "plan", "name": "Plan" }
                                            ]
                                        }
                                    ]
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        send(
                            &mut s2c_write,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": "ses_oc_mock",
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": "tc-1",
                                        "title": "bash",
                                        "kind": "execute",
                                        "status": "completed",
                                        "rawOutput": {
                                            "output": "mock-stdout",
                                            "metadata": { "exit": 0, "output": "mock-stdout" }
                                        }
                                    }
                                }
                            }),
                        );
                        send(
                            &mut s2c_write,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {}
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io_for_harness(HarnessKind::OpenCode, s2c_read, c2s_write);
        assert_eq!(client.harness(), HarnessKind::OpenCode);
        let init = client.initialize().expect("init");
        assert_eq!(init.agent_name.as_deref(), Some("OpenCode"));
        let opened = client.session_new("C:\\repo", &[]).expect("session_new");
        assert_eq!(
            opened.current_model_id.as_deref(),
            Some("magpie/group/deepseek-flash")
        );
        // Falls back from -32601 `session/set_mode` to `session/set_config_option("mode", "plan")`.
        let mode_outcome = client
            .session_set_mode(&opened.session_id, "plan")
            .expect("mode fallback");
        assert!(
            mode_outcome.used_config_option_fallback,
            "OpenCode -32601 fallback must report used_config_option_fallback=true"
        );
        let req_id = client
            .session_prompt_async(&opened.session_id, "ping")
            .expect("prompt");
        let mut saw_normalized_tool = false;
        let mut saw_done = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match client.event_receiver().recv_timeout(Duration::from_millis(200)) {
                Ok(AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ToolUpdate(tool),
                    ..
                }) => {
                    assert_eq!(
                        tool.raw_output
                            .as_ref()
                            .and_then(|v| v.get("stdout"))
                            .and_then(Value::as_str),
                        Some("mock-stdout")
                    );
                    assert_eq!(
                        tool.raw_output
                            .as_ref()
                            .and_then(|v| v.get("exitCode"))
                            .and_then(Value::as_i64),
                        Some(0)
                    );
                    saw_normalized_tool = true;
                }
                Ok(AgyEvent::PromptCompleted {
                    request_id,
                    stop_reason,
                    error,
                    ..
                }) if request_id == req_id => {
                    assert!(error.is_none());
                    assert_eq!(stop_reason, "end_turn");
                    saw_done = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(saw_normalized_tool);
        assert!(saw_done);
        let _ = client.shutdown(Duration::from_secs(2));
        let _ = srv.join();
    }

    #[test]
    fn wo204_profile_diff_flag_and_opencode_draft_mode_isolation() {
        use crate::model::{
            AGY_MODE_ACCEPT_EDITS, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AgyModeOption,
            WorkbenchStore, opencode_mode_catalog,
        };

        // 1. `diff_null_old_text_is_new_file` controls whether `oldText: null` emits a whole-file diff.
        let update = AgyToolCallUpdate {
            tool_call_id: "diff-1".to_string(),
            name: Some("write".to_string()),
            title: Some("write".to_string()),
            kind: Some("edit".to_string()),
            status: Some("completed".to_string()),
            args: None,
            raw_output: None,
            content: vec![json!({
                "type": "diff",
                "path": "src/new_file.rs",
                "oldText": null,
                "newText": "pub fn hi() {}\n"
            })],
            locations: vec!["src/new_file.rs".to_string()],
        };
        let (_, diffs_enabled) = build_acp_tool_call_record("item-1", &update, None, None, true);
        assert_eq!(diffs_enabled.len(), 1);
        assert_eq!(diffs_enabled[0].path, "src/new_file.rs");

        let (_, diffs_disabled) = build_acp_tool_call_record("item-2", &update, None, None, false);
        assert!(
            diffs_disabled.is_empty(),
            "profile with diff_null_old_text_is_new_file=false must not fabricate whole-file diff"
        );

        // 2. OpenCode catalog never contains Agy's skip-permissions option.
        let oc_modes = opencode_mode_catalog();
        assert_eq!(
            oc_modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["build", "plan"]
        );
        assert!(
            oc_modes
                .iter()
                .all(|m| !AgyModeOption::is_dangerously_skip_permissions_mode_id(&m.id))
        );

        // 3. Agy & OpenCode draft mode prefs are strictly isolated in `WorkbenchStore`.
        let mut store = WorkbenchStore::empty_state();
        store.start_new_thread_with_harness(None, HarnessKind::Agy);
        store
            .set_agy_new_thread_mode_pref(AGY_MODE_ACCEPT_EDITS)
            .expect("set agy draft mode");
        assert_eq!(
            store.agy_new_thread_mode_pref.as_deref(),
            Some(AGY_MODE_ACCEPT_EDITS)
        );
        assert_eq!(
            store.acp_new_thread_mode_pref(HarnessKind::OpenCode),
            None
        );

        store.set_new_thread_harness(HarnessKind::OpenCode);
        assert!(
            store
                .set_opencode_new_thread_mode_pref(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
                .is_err(),
            "OpenCode must reject Agy skip-permissions mode"
        );
        store
            .set_opencode_new_thread_mode_pref("plan")
            .expect("set opencode draft mode");
        assert_eq!(
            store.acp_new_thread_mode_pref(HarnessKind::OpenCode),
            Some("plan")
        );
        assert_eq!(
            store.agy_new_thread_mode_pref.as_deref(),
            Some(AGY_MODE_ACCEPT_EDITS),
            "setting OpenCode draft mode must not overwrite Agy draft mode"
        );
        let oc_view = store.active_opencode_mode_view().expect("opencode view");
        assert_eq!(oc_view.mode_id, "plan");
        assert!(
            oc_view
                .available_modes
                .iter()
                .all(|m| !AgyModeOption::is_dangerously_skip_permissions_mode_id(&m.id))
        );

        // Consuming OpenCode draft mode leaves Agy draft mode untouched.
        assert_eq!(
            store.take_opencode_new_thread_mode_pref().as_deref(),
            Some("plan")
        );
        assert_eq!(
            store.acp_new_thread_mode_pref(HarnessKind::OpenCode),
            None
        );
        assert_eq!(
            store.agy_new_thread_mode_pref.as_deref(),
            Some(AGY_MODE_ACCEPT_EDITS)
        );
    }

    #[test]
    #[ignore = "Live OpenCode 1.19+ ACP + pi-deepseek (magpie) end-to-end verification"]
    fn wo204_live_opencode_acp_pi_deepseek_roundtrip() {
        use crate::process::discover_opencode_binary_detailed;

        let discovered = discover_opencode_binary_detailed(None)
            .expect("local opencode binary must be discoverable on this host");
        eprintln!(
            "[WO-204 LIVE] discovered opencode binary: {} (source={})",
            discovered.path.display(),
            discovered.source.as_str()
        );

        let home = std::env::home_dir().expect("resolve user home dir");
        let models_json_path = home.join(".pi").join("agent").join("models.json");
        let models_raw = std::fs::read_to_string(&models_json_path)
            .expect("read local ~/.pi/agent/models.json");
        let models_val: Value =
            serde_json::from_str(&models_raw).expect("parse ~/.pi/agent/models.json");
        let magpie = models_val
            .get("providers")
            .and_then(|p| p.get("magpie"))
            .expect("providers.magpie entry in ~/.pi/agent/models.json");
        let base_url = magpie
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .expect("providers.magpie.baseUrl must be present");
        let api_key = magpie
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .expect("providers.magpie.apiKey must be present");
        eprintln!("[WO-204 LIVE] magpie provider loaded (baseUrl={base_url}, apiKey=<redacted>)");

        // Build isolated in-memory OPENCODE_CONFIG_CONTENT without mutating ~/.config/opencode/opencode.json.
        let target_model = "magpie/group/deepseek-flash";
        let opencode_config = json!({
            "$schema": "https://opencode.ai/config.json",
            "model": target_model,
            "provider": {
                "magpie": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Magpie",
                    "options": {
                        "baseURL": base_url,
                        "apiKey": api_key
                    },
                    "models": {
                        "group/deepseek-flash": {
                            "name": "DeepSeek Flash"
                        }
                    }
                }
            }
        });

        let temp_cwd = std::env::temp_dir().join(format!(
            "p4d-wo204-live-opencode-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp_cwd);
        std::fs::create_dir_all(&temp_cwd).expect("create isolated temp cwd");
        let cwd_str = temp_cwd.to_string_lossy().to_string();

        let launch_cfg = AgyLaunchConfig::for_harness(HarnessKind::OpenCode, discovered.path)
            .with_cwd(&temp_cwd)
            .with_env("OPENCODE_CONFIG_CONTENT", opencode_config.to_string());

        let mut client = AgyClient::spawn(&launch_cfg).expect("spawn OpenCode ACP client");
        let job = client.job().expect("ManagedProcessTree Job Object");
        let root_pid = client.root_pid();
        eprintln!("[WO-204 LIVE] spawned OpenCode ACP process (root_pid={root_pid:?})");

        let init = client
            .initialize_with_timeout(Duration::from_secs(30))
            .expect("OpenCode ACP initialize");
        assert_eq!(init.protocol_version, 1);
        eprintln!(
            "[WO-204 LIVE] initialize ok: agent={:?} version={:?} loadSession={} image={:?}",
            init.agent_name,
            init.agent_version,
            init.supports_load_session,
            init.supports_image_prompt
        );

        let opened = client
            .session_new(&cwd_str, &[])
            .expect("OpenCode ACP session/new");
        eprintln!(
            "[WO-204 LIVE] session/new ok: session_id={} current_model={:?} available_models={} current_mode={:?}",
            opened.session_id,
            opened.current_model_id,
            opened.available_models.len(),
            opened
                .modes
                .as_ref()
                .and_then(|m| m.current_mode_id.as_deref())
        );

        if opened.current_model_id.as_deref() != Some(target_model) {
            let updated_opts = client
                .session_set_config_option(&opened.session_id, "model", target_model)
                .expect("select magpie/group/deepseek-flash via session/set_config_option");
            eprintln!(
                "[WO-204 LIVE] switched model to {target_model} (configOptions={})",
                updated_opts.len()
            );
        }

        let prompt_text = "Reply with exactly: P4D_WO204_LIVE_OK";
        let req_id = client
            .session_prompt_async(&opened.session_id, prompt_text)
            .expect("dispatch session/prompt");

        let mut assistant_text = String::new();
        let mut final_stop_reason: Option<String> = None;
        let mut final_error: Option<String> = None;
        let deadline = Instant::now() + Duration::from_secs(90);

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match client
                .event_receiver()
                .recv_timeout(remaining.min(Duration::from_secs(2)))
            {
                Ok(AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::AgentText { text, .. },
                    ..
                }) => {
                    assistant_text.push_str(&text);
                }
                Ok(AgyEvent::PromptCompleted {
                    request_id,
                    stop_reason,
                    error,
                    usage,
                    ..
                }) if request_id == req_id => {
                    eprintln!(
                        "[WO-204 LIVE] PromptCompleted: stop_reason={stop_reason} error={:?} usage={:?}",
                        error.as_ref().map(|e| &e.message),
                        usage
                    );
                    final_stop_reason = Some(stop_reason);
                    final_error = error.map(|e| e.message);
                    break;
                }
                Ok(AgyEvent::TransportClosed {
                    reason,
                    recent_stderr,
                }) => {
                    panic!(
                        "OpenCode ACP transport closed prematurely: {reason} | stderr={recent_stderr:?}"
                    );
                }
                Ok(_) => {}
                Err(flume::RecvTimeoutError::Timeout) => continue,
                Err(flume::RecvTimeoutError::Disconnected) => {
                    panic!("OpenCode ACP event channel disconnected before PromptCompleted");
                }
            }
        }

        eprintln!(
            "[WO-204 LIVE] assistant_reply={:?}",
            assistant_text.trim()
        );

        let shutdown_res = client.shutdown(Duration::from_secs(5));
        let surviving_client_pids = client.alive_pids().expect("query client alive_pids");
        let surviving_job_pids = job.alive_pids().expect("query Job Object alive_pids");
        eprintln!(
            "[WO-204 LIVE] shutdown={shutdown_res:?} surviving_client_pids={surviving_client_pids:?} surviving_job_pids={surviving_job_pids:?}"
        );
        let _ = std::fs::remove_dir_all(&temp_cwd);

        shutdown_res.expect("clean OpenCode ACP shutdown");
        assert!(
            surviving_client_pids.is_empty(),
            "expected 0 surviving client PIDs after shutdown, found {surviving_client_pids:?}"
        );
        assert!(
            surviving_job_pids.is_empty(),
            "expected 0 surviving Job Object PIDs after shutdown, found {surviving_job_pids:?}"
        );
        assert!(
            final_error.is_none(),
            "unexpected OpenCode ACP prompt error: {final_error:?}"
        );
        assert_eq!(
            final_stop_reason.as_deref(),
            Some("end_turn"),
            "expected stopReason == end_turn"
        );
        assert!(
            assistant_text.contains("P4D_WO204_LIVE_OK"),
            "expected assistant reply to contain P4D_WO204_LIVE_OK, got: {:?}",
            assistant_text
        );
    }

    #[test]
    fn wo205_acp_harness_profiles_for_qwen_kilo_omp_cline() {
        use crate::harness::acp_profile::{
            AcpHarnessProfile, CLINE_ACP_PROFILE, KILO_ACP_PROFILE, OMP_ACP_PROFILE,
            QWEN_CODE_ACP_PROFILE,
        };

        let qwen = AcpHarnessProfile::for_harness(HarnessKind::QwenCode).expect("qwen profile");
        assert_eq!(qwen, &QWEN_CODE_ACP_PROFILE);
        assert_eq!(qwen.kind, HarnessKind::QwenCode);
        assert_eq!(qwen.acp_args, &["--acp"]);
        assert!(qwen.extra_env.is_empty());
        assert!(!qwen.supports_agy_background_observer);
        assert!(!qwen.supports_agy_gemini_rules);
        assert!(!qwen.supports_agy_quota_banner);
        assert!(qwen.diff_null_old_text_is_new_file);
        assert!(!qwen.normalize_opencode_raw_output);
        assert_eq!(qwen.default_interaction_mode, Some("default"));

        let kilo = AcpHarnessProfile::for_harness(HarnessKind::Kilo).expect("kilo profile");
        assert_eq!(kilo, &KILO_ACP_PROFILE);
        assert_eq!(kilo.kind, HarnessKind::Kilo);
        assert_eq!(kilo.acp_args, &["acp"]);
        assert!(
            kilo.extra_env
                .contains(&("KILO_ENABLE_QUESTION_TOOL", "false"))
        );
        assert!(!kilo.supports_agy_background_observer);
        assert!(!kilo.supports_agy_gemini_rules);
        assert!(!kilo.supports_agy_quota_banner);
        assert!(kilo.diff_null_old_text_is_new_file);
        assert!(kilo.normalize_opencode_raw_output);
        assert_eq!(kilo.default_interaction_mode, Some("code"));

        let omp = AcpHarnessProfile::for_harness(HarnessKind::Omp).expect("omp profile");
        assert_eq!(omp, &OMP_ACP_PROFILE);
        assert_eq!(omp.kind, HarnessKind::Omp);
        assert_eq!(omp.acp_args, &["acp"]);
        assert!(omp.extra_env.contains(&("PI_NO_PTY", "1")));
        assert!(!omp.supports_agy_background_observer);
        assert!(!omp.supports_agy_gemini_rules);
        assert!(!omp.supports_agy_quota_banner);
        assert!(omp.diff_null_old_text_is_new_file);
        assert!(!omp.normalize_opencode_raw_output);
        assert_eq!(omp.default_interaction_mode, Some("default"));

        let cline = AcpHarnessProfile::for_harness(HarnessKind::Cline).expect("cline profile");
        assert_eq!(cline, &CLINE_ACP_PROFILE);
        assert_eq!(cline.kind, HarnessKind::Cline);
        assert_eq!(cline.acp_args, &["--acp"]);
        assert!(
            cline
                .extra_env
                .contains(&("CLINE_SESSION_BACKEND_MODE", "local"))
        );
        assert!(!cline.supports_agy_background_observer);
        assert!(!cline.supports_agy_gemini_rules);
        assert!(!cline.supports_agy_quota_banner);
        assert!(cline.diff_null_old_text_is_new_file);
        assert!(!cline.normalize_opencode_raw_output);
        assert_eq!(cline.default_interaction_mode, Some("act"));
    }

    #[test]
    fn wo205_harness_kind_roundtrip_and_acp_flags() {
        use crate::model::{display_harness_name, short_harness_badge};

        assert_eq!(HarnessKind::ALL.len(), 8);
        assert!(HarnessKind::ALL.contains(&HarnessKind::QwenCode));
        assert!(HarnessKind::ALL.contains(&HarnessKind::Kilo));
        assert!(HarnessKind::ALL.contains(&HarnessKind::Omp));
        assert!(HarnessKind::ALL.contains(&HarnessKind::Cline));

        // QwenCode
        assert_eq!(HarnessKind::QwenCode.code(), "qwen");
        assert_eq!(HarnessKind::QwenCode.label(), "Qwen Code");
        assert_eq!(display_harness_name(HarnessKind::QwenCode), "Qwen Code");
        assert_eq!(short_harness_badge(HarnessKind::QwenCode), "Qwen");
        for alias in ["qwen", "qwen-code", "qwencode", "QwenCode", " QWEN-CODE "] {
            assert_eq!(HarnessKind::from_code(alias), Some(HarnessKind::QwenCode));
        }
        assert!(HarnessKind::QwenCode.is_acp());
        assert!(!HarnessKind::QwenCode.is_agy_native());

        // Kilo
        assert_eq!(HarnessKind::Kilo.code(), "kilo");
        assert_eq!(HarnessKind::Kilo.label(), "Kilo");
        assert_eq!(display_harness_name(HarnessKind::Kilo), "Kilo");
        assert_eq!(short_harness_badge(HarnessKind::Kilo), "Kilo");
        for alias in ["kilo", "kilo-code", "kilocode", "KiloCode"] {
            assert_eq!(HarnessKind::from_code(alias), Some(HarnessKind::Kilo));
        }
        assert!(HarnessKind::Kilo.is_acp());
        assert!(!HarnessKind::Kilo.is_agy_native());

        // Omp
        assert_eq!(HarnessKind::Omp.code(), "omp");
        assert_eq!(HarnessKind::Omp.label(), "OMP");
        assert_eq!(display_harness_name(HarnessKind::Omp), "OMP");
        assert_eq!(short_harness_badge(HarnessKind::Omp), "OMP");
        for alias in ["omp", "oh-my-pi", "OH-MY-PI"] {
            assert_eq!(HarnessKind::from_code(alias), Some(HarnessKind::Omp));
        }
        assert!(HarnessKind::Omp.is_acp());
        assert!(!HarnessKind::Omp.is_agy_native());

        // Cline
        assert_eq!(HarnessKind::Cline.code(), "cline");
        assert_eq!(HarnessKind::Cline.label(), "Cline");
        assert_eq!(display_harness_name(HarnessKind::Cline), "Cline");
        assert_eq!(short_harness_badge(HarnessKind::Cline), "Cline");
        assert_eq!(HarnessKind::from_code("cline"), Some(HarnessKind::Cline));
        assert_eq!(HarnessKind::from_code("Cline"), Some(HarnessKind::Cline));
        assert!(HarnessKind::Cline.is_acp());
        assert!(!HarnessKind::Cline.is_agy_native());

        // Native Agy vs non-ACP
        assert!(HarnessKind::Agy.is_acp());
        assert!(HarnessKind::Agy.is_agy_native());
        assert!(!HarnessKind::Codex.is_acp());
        assert!(!HarnessKind::Pi.is_acp());
    }

    #[test]
    fn wo205_per_harness_mode_catalog_and_draft_mode_isolation() {
        use crate::model::{
            AGY_MODE_ACCEPT_EDITS, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AgyModeOption,
            WorkbenchStore, acp_default_mode_id, acp_mode_catalog,
        };

        let expected_catalogs: &[(HarnessKind, &str, &[&str])] = &[
            (HarnessKind::OpenCode, "build", &["build", "plan"]),
            (
                HarnessKind::QwenCode,
                "default",
                &["default", "plan", "auto-edit", "auto", "yolo"],
            ),
            (
                HarnessKind::Kilo,
                "code",
                &["code", "plan", "ask", "debug", "orchestrator"],
            ),
            (HarnessKind::Omp, "default", &["default", "plan"]),
            (HarnessKind::Cline, "act", &["act", "plan"]),
        ];

        for &(harness, default_mode, expected_ids) in expected_catalogs {
            assert_eq!(acp_default_mode_id(harness), Some(default_mode));
            let catalog = acp_mode_catalog(harness);
            let ids: Vec<&str> = catalog.iter().map(|m| m.id.as_str()).collect();
            assert_eq!(ids, expected_ids, "mode catalog mismatch for {harness:?}");
            assert!(
                catalog
                    .iter()
                    .all(|m| !AgyModeOption::is_dangerously_skip_permissions_mode_id(&m.id)),
                "{harness:?} must never expose agy dangerously-skip-permissions"
            );
        }

        let mut store = WorkbenchStore::empty_state();
        store.start_new_thread_with_harness(None, HarnessKind::Agy);
        store
            .set_agy_new_thread_mode_pref(AGY_MODE_ACCEPT_EDITS)
            .expect("agy draft pref");

        // All non-Agy ACP harnesses must reject dangerously-skip-permissions.
        for &(harness, _, _) in expected_catalogs {
            assert!(
                store
                    .set_acp_new_thread_mode_pref(harness, AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
                    .is_err(),
                "{harness:?} must reject agy skip-permissions"
            );
        }

        // Set distinct non-default modes across all 5 non-Agy ACP harnesses and verify isolation.
        store
            .set_acp_new_thread_mode_pref(HarnessKind::OpenCode, "plan")
            .unwrap();
        store
            .set_acp_new_thread_mode_pref(HarnessKind::QwenCode, "auto-edit")
            .unwrap();
        store
            .set_acp_new_thread_mode_pref(HarnessKind::Kilo, "debug")
            .unwrap();
        store
            .set_acp_new_thread_mode_pref(HarnessKind::Omp, "plan")
            .unwrap();
        store
            .set_acp_new_thread_mode_pref(HarnessKind::Cline, "plan")
            .unwrap();

        assert_eq!(
            store.agy_new_thread_mode_pref.as_deref(),
            Some(AGY_MODE_ACCEPT_EDITS)
        );
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::OpenCode), Some("plan"));
        assert_eq!(
            store.acp_new_thread_mode_pref(HarnessKind::QwenCode),
            Some("auto-edit")
        );
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::Kilo), Some("debug"));
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::Omp), Some("plan"));
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::Cline), Some("plan"));

        // Active mode views reflect each harness cleanly without cross-leak.
        for (harness, expected_mode) in [
            (HarnessKind::QwenCode, "auto-edit"),
            (HarnessKind::Kilo, "debug"),
            (HarnessKind::Omp, "plan"),
            (HarnessKind::Cline, "plan"),
        ] {
            store.set_new_thread_harness(harness);
            let view = store
                .active_acp_mode_view(harness)
                .expect("active non-agy ACP mode view");
            assert_eq!(view.mode_id, expected_mode);
            assert!(
                view.available_modes
                    .iter()
                    .all(|m| !AgyModeOption::is_dangerously_skip_permissions_mode_id(&m.id))
            );
        }

        // Consuming Kilo's pref does not disturb QwenCode, Omp, Cline, OpenCode, or Agy.
        assert_eq!(
            store.take_acp_new_thread_mode_pref(HarnessKind::Kilo).as_deref(),
            Some("debug")
        );
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::Kilo), None);
        assert_eq!(
            store.acp_new_thread_mode_pref(HarnessKind::QwenCode),
            Some("auto-edit")
        );
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::Cline), Some("plan"));
        assert_eq!(
            store.agy_new_thread_mode_pref.as_deref(),
            Some(AGY_MODE_ACCEPT_EDITS)
        );

        // Resetting a harness to its default mode clears the stored pref.
        store
            .set_acp_new_thread_mode_pref(HarnessKind::Cline, "act")
            .unwrap();
        assert_eq!(store.acp_new_thread_mode_pref(HarnessKind::Cline), None);
        assert_eq!(store.take_acp_new_thread_mode_pref(HarnessKind::Cline), None);
    }

    #[test]
    fn wo205_harness_aware_initial_mode_gate_and_skip_permissions_rejection() {
        use crate::command::{CoreEvent, CoreRuntime, CoreRuntimeConfig, UiCommand};
        use crate::model::{
            AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS, AgyModeOption, SubmitOrigin, WorkbenchStore,
        };

        // 1. P1: Qwen Code `auto` is allowed as an initial mode, while Agy `auto` remains blocked.
        assert!(AgyModeOption::is_safe_initial_mode_id_for(
            HarnessKind::QwenCode,
            "auto"
        ));
        assert!(AgyModeOption::is_safe_initial_mode_id_for(
            HarnessKind::QwenCode,
            "auto-edit"
        ));
        assert!(AgyModeOption::is_safe_initial_mode_id_for(
            HarnessKind::QwenCode,
            "yolo"
        ));
        assert!(!AgyModeOption::is_safe_initial_mode_id_for(
            HarnessKind::Agy,
            "auto"
        ));
        assert!(AgyModeOption::is_safe_initial_mode_id_for(
            HarnessKind::Agy,
            AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
        ));
        for non_agy in [
            HarnessKind::OpenCode,
            HarnessKind::QwenCode,
            HarnessKind::Kilo,
            HarnessKind::Omp,
            HarnessKind::Cline,
        ] {
            assert!(
                !AgyModeOption::is_safe_initial_mode_id_for(
                    non_agy,
                    AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS
                ),
                "{non_agy:?} must reject dangerously-skip-permissions as initial mode"
            );
            assert!(!AgyModeOption::is_safe_initial_mode_id_for(non_agy, "   "));
        }

        // 2. P2-1: Non-Agy `AgyClient::session_set_mode` explicitly rejects dangerously-skip-permissions.
        {
            let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
            let (s2c_read, s2c_write) = std::io::pipe().expect("s2c pipe");
            let mut qwen_client =
                AgyClient::from_io_for_harness(HarnessKind::QwenCode, s2c_read, c2s_write);
            let skip_err = qwen_client
                .session_set_mode("ses-qwen-1", AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
                .expect_err("non-Agy client must reject dangerously-skip-permissions");
            assert!(skip_err.message.contains("Qwen Code"));
            drop(s2c_write);
            drop(c2s_read);
            let _ = qwen_client.shutdown(Duration::from_secs(1));
        }

        // 3. P1 + P2-1 + P2-2: CoreWorker StageNewAgyThreadPermission + SubmitPrompt + SetAgySessionMode
        //    and `WorkbenchStore` hydration defense against dirty persisted skip-permissions.
        let mut cfg = CoreRuntimeConfig::default();
        cfg.enable_control_pipe = false;
        let runtime = CoreRuntime::spawn_in_memory(cfg);
        let ws_dir =
            std::env::temp_dir().join(format!("p4d-wo205-mode-gate-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&ws_dir);
        runtime
            .try_send(UiCommand::OpenWorkspace {
                path: ws_dir.to_string_lossy().to_string(),
            })
            .unwrap();
        let ws_id = loop {
            match runtime
                .receiver()
                .recv_timeout(Duration::from_secs(5))
                .expect("wait WorkspaceOpened")
                .event
            {
                CoreEvent::WorkspaceOpened { project, .. } => break project.id,
                _ => continue,
            }
        };

        // Qwen Code `auto` stages cleanly and persists onto the new QwenCode thread.
        runtime
            .try_send(UiCommand::StageNewAgyThreadPermission {
                harness: HarnessKind::QwenCode,
                mode_id: Some("auto".into()),
            })
            .unwrap();
        runtime
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "qwen auto initial mode".into(),
                harness: HarnessKind::QwenCode,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        let (qwen_thread, qwen_user_item) = loop {
            match runtime
                .receiver()
                .recv_timeout(Duration::from_secs(5))
                .expect("wait Qwen PromptSubmitted")
                .event
            {
                CoreEvent::PromptSubmitted {
                    thread, user_item, ..
                } if thread.harness == HarnessKind::QwenCode => {
                    assert_eq!(thread.permission_mode.as_deref(), Some("auto"));
                    break (thread, user_item);
                }
                CoreEvent::Error { operation, message }
                    if operation == "StageNewAgyThreadPermission" =>
                {
                    panic!("Qwen Code auto must not be rejected: {message}");
                }
                _ => continue,
            }
        };
        let qwen_tid = qwen_thread.id.clone();

        // P2-1: `hydrate_agy_mode_from_summary` rejects persisted dangerously-skip-permissions on non-Agy threads.
        let mut store = WorkbenchStore::empty_state();
        let mut dirty_qwen_thread = qwen_thread;
        dirty_qwen_thread.id = "thr-qwen-dirty".to_string();
        dirty_qwen_thread.permission_mode = Some(AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string());
        store.apply_prompt_submitted(
            dirty_qwen_thread,
            qwen_user_item,
            true,
            &SubmitOrigin::default(),
        );
        assert_eq!(store.agy_confirmed_mode_for("thr-qwen-dirty"), None);
        let view = store
            .active_acp_mode_view(HarnessKind::QwenCode)
            .expect("qwen mode view");
        assert_eq!(view.mode_id, "default");

        // SetAgySessionMode on QwenCode MUST explicitly reject dangerously-skip-permissions.
        runtime
            .try_send(UiCommand::SetAgySessionMode {
                thread_id: qwen_tid,
                mode_id: AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
            })
            .unwrap();
        let mut saw_skip_rejected = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(seq) = runtime.receiver().recv_timeout(Duration::from_millis(200))
                && let CoreEvent::Error { operation, message } = seq.event
                && operation == "SetAgySessionMode"
            {
                assert!(message.contains("Qwen Code"));
                saw_skip_rejected = true;
                break;
            }
        }
        assert!(
            saw_skip_rejected,
            "SetAgySessionMode must reject dangerously-skip-permissions for QwenCode"
        );

        // Kilo default mode (`code`) is treated as default and NOT persisted as an explicit override.
        runtime
            .try_send(UiCommand::StageNewAgyThreadPermission {
                harness: HarnessKind::Kilo,
                mode_id: Some("code".into()),
            })
            .unwrap();
        runtime
            .try_send(UiCommand::SubmitPrompt {
                request_next_prompts: false,
                workspace_id: ws_id.clone(),
                thread_id: None,
                content: "kilo default mode".into(),
                harness: HarnessKind::Kilo,
                model_id: None,
                thinking_level: None,
                origin: SubmitOrigin::default(),
                references: Vec::new(),
            })
            .unwrap();
        loop {
            match runtime
                .receiver()
                .recv_timeout(Duration::from_secs(5))
                .expect("wait Kilo PromptSubmitted")
                .event
            {
                CoreEvent::PromptSubmitted { thread, .. }
                    if thread.harness == HarnessKind::Kilo =>
                {
                    assert_eq!(thread.permission_mode, None);
                    break;
                }
                _ => continue,
            }
        }

        // Native Agy `auto` is still rejected at StageNewAgyThreadPermission with harness label.
        runtime
            .try_send(UiCommand::StageNewAgyThreadPermission {
                harness: HarnessKind::Agy,
                mode_id: Some("auto".into()),
            })
            .unwrap();
        let mut saw_agy_auto_rejected = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(seq) = runtime.receiver().recv_timeout(Duration::from_millis(200))
                && let CoreEvent::Error { operation, message } = seq.event
                && operation == "StageNewAgyThreadPermission"
            {
                assert!(message.contains("agy"));
                saw_agy_auto_rejected = true;
                break;
            }
        }
        assert!(saw_agy_auto_rejected, "Agy auto must still be rejected");

        runtime.shutdown_sync();
        let _ = std::fs::remove_dir_all(&ws_dir);
    }

    #[test]
    fn wo205_discover_acp_binaries_precedence_and_launch_configs() {
        use crate::process::discovery::{AcpBinarySource, discover_acp_binary_with_inputs};

        let cases: &[(HarnessKind, &str, &str, &[&str])] = &[
            (
                HarnessKind::QwenCode,
                "WORKBENCH_QWEN_PATH",
                if cfg!(windows) { "qwen.cmd" } else { "qwen" },
                &["--acp"],
            ),
            (
                HarnessKind::Kilo,
                "WORKBENCH_KILO_PATH",
                if cfg!(windows) { "kilo.cmd" } else { "kilo" },
                &["acp"],
            ),
            (
                HarnessKind::Omp,
                "WORKBENCH_OMP_PATH",
                if cfg!(windows) { "omp.exe" } else { "omp" },
                &["acp"],
            ),
            (
                HarnessKind::Cline,
                "WORKBENCH_CLINE_PATH",
                if cfg!(windows) { "cline.exe" } else { "cline" },
                &["--acp"],
            ),
        ];

        let root = std::env::temp_dir().join(format!(
            "p4d-wo205-acp-disc-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        for &(harness, env_var, bin_name, expected_args) in cases {
            let sub = root.join(harness.code());
            let override_dir = sub.join("override");
            let env_dir = sub.join("env");
            let path_dir = sub.join("path");
            let appdata_dir = sub.join("appdata");
            let npm_dir = appdata_dir.join("npm");
            let profile_dir = sub.join("home");
            let local_bin_dir = profile_dir.join(".local").join("bin");
            for d in [
                &override_dir,
                &env_dir,
                &path_dir,
                &npm_dir,
                &local_bin_dir,
            ] {
                std::fs::create_dir_all(d).unwrap();
            }

            let make_bin = |dir: &std::path::Path| -> PathBuf {
                let p = dir.join(bin_name);
                std::fs::write(&p, "@echo off\r\n").unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mut perms = std::fs::metadata(&p).unwrap().permissions();
                    perms.set_mode(0o755);
                    std::fs::set_permissions(&p, perms).unwrap();
                }
                p
            };

            let b_override = make_bin(&override_dir);
            let b_env = make_bin(&env_dir);
            let b_path = make_bin(&path_dir);
            let b_npm = make_bin(&npm_dir);
            let b_local = make_bin(&local_bin_dir);
            let path_os = path_dir.as_os_str();

            let r1 = discover_acp_binary_with_inputs(
                harness,
                Some(&b_override),
                Some(&b_env),
                Some(path_os),
                Some(&appdata_dir),
                Some(&profile_dir),
            )
            .unwrap();
            assert_eq!(r1.source, AcpBinarySource::ExplicitOverride);
            assert_eq!(r1.path, b_override);

            let r2 = discover_acp_binary_with_inputs(
                harness,
                None,
                Some(&b_env),
                Some(path_os),
                Some(&appdata_dir),
                Some(&profile_dir),
            )
            .unwrap();
            assert_eq!(r2.source, AcpBinarySource::EnvOverride(env_var));
            assert_eq!(r2.source.as_str(), env_var);
            assert_eq!(r2.path, b_env);

            let r3 = discover_acp_binary_with_inputs(
                harness,
                None,
                None,
                Some(path_os),
                Some(&appdata_dir),
                Some(&profile_dir),
            )
            .unwrap();
            assert_eq!(r3.source, AcpBinarySource::PathLookup);
            assert_eq!(r3.path, b_path);

            let r4 = discover_acp_binary_with_inputs(
                harness,
                None,
                None,
                None,
                Some(&appdata_dir),
                Some(&profile_dir),
            )
            .unwrap();
            assert_eq!(r4.source, AcpBinarySource::AppDataNpm);
            assert_eq!(r4.path, b_npm);

            let r5 = discover_acp_binary_with_inputs(
                harness,
                None,
                None,
                None,
                None,
                Some(&profile_dir),
            )
            .unwrap();
            assert_eq!(r5.source, AcpBinarySource::UserLocalBin);
            assert_eq!(r5.path, b_local);

            assert!(
                discover_acp_binary_with_inputs(harness, None, None, None, None, None).is_none()
            );

            let cfg = AgyLaunchConfig::discover_for_harness(harness, Some(&b_override))
                .expect("discover_for_harness with explicit override");
            assert_eq!(cfg.harness, harness);
            assert_eq!(cfg.program, b_override);
            assert_eq!(
                cfg.args,
                expected_args
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    fn wo205_load_local_magpie_provider() -> (String, String) {
        let home = std::env::home_dir().expect("resolve user home dir");
        let models_json_path = home.join(".pi").join("agent").join("models.json");
        let models_raw = std::fs::read_to_string(&models_json_path)
            .expect("read local ~/.pi/agent/models.json");
        let models_val: Value =
            serde_json::from_str(&models_raw).expect("parse ~/.pi/agent/models.json");
        let magpie = models_val
            .get("providers")
            .and_then(|p| p.get("magpie"))
            .expect("providers.magpie entry in ~/.pi/agent/models.json");
        let base_url = magpie
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .expect("providers.magpie.baseUrl must be present")
            .to_string();
        let api_key = magpie
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .expect("providers.magpie.apiKey must be present")
            .to_string();
        (base_url, api_key)
    }

    fn wo205_discover_or_probe_launch(kind: HarnessKind) -> AgyLaunchConfig {
        if let Ok(cfg) = AgyLaunchConfig::discover_for_harness(kind, None) {
            return cfg;
        }
        let probe_root = std::env::temp_dir().join("p4d-orca-probe");
        let candidates: Vec<PathBuf> = match kind {
            HarnessKind::QwenCode => vec![
                probe_root.join("qwen").join("node_modules").join(".bin").join("qwen.cmd"),
                probe_root.join("qwen").join("node_modules").join(".bin").join("qwen"),
            ],
            HarnessKind::Kilo => vec![
                probe_root
                    .join("kilo")
                    .join("node_modules")
                    .join("@kilocode")
                    .join("cli-windows-x64")
                    .join("bin")
                    .join("kilo.exe"),
                probe_root.join("kilo").join("node_modules").join(".bin").join("kilo.cmd"),
                probe_root.join("kilo").join("node_modules").join(".bin").join("kilo"),
            ],
            HarnessKind::Omp => vec![
                probe_root.join("omp").join("node_modules").join(".bin").join("omp.cmd"),
                probe_root.join("omp").join("node_modules").join(".bin").join("omp"),
            ],
            HarnessKind::Cline => vec![
                probe_root
                    .join("cline")
                    .join("node_modules")
                    .join("@cline")
                    .join("cli-windows-x64")
                    .join("bin")
                    .join("cline.exe"),
                probe_root.join("cline").join("node_modules").join(".bin").join("cline.cmd"),
                probe_root.join("cline").join("node_modules").join(".bin").join("cline"),
            ],
            _ => Vec::new(),
        };
        let fallback = candidates
            .into_iter()
            .find(|p| p.is_file())
            .unwrap_or_else(|| {
                panic!(
                    "could not discover {} binary via PATH/user bins or %TEMP%\\p4d-orca-probe",
                    kind.label()
                )
            });
        AgyLaunchConfig::discover_for_harness(kind, Some(&fallback))
            .expect("build launch config from probe fallback binary")
    }

    fn wo205_run_live_acp_roundtrip<F>(
        tag: &str,
        launch_cfg: AgyLaunchConfig,
        work_cwd: &Path,
        cleanup_root: &Path,
        expected_token: &str,
        after_session_new: F,
    ) where
        F: FnOnce(&mut AgyClient, &AgySessionOpenResult),
    {
        eprintln!(
            "[WO-205 LIVE {tag}] spawning {} args={:?}",
            launch_cfg.program.display(),
            launch_cfg.args
        );
        let cwd_str = work_cwd.to_string_lossy().to_string();
        let mut client =
            AgyClient::spawn(&launch_cfg).unwrap_or_else(|e| panic!("spawn {tag} ACP failed: {e}"));
        let job = client.job().expect("ManagedProcessTree Job Object");
        let root_pid = client.root_pid();
        eprintln!("[WO-205 LIVE {tag}] spawned (root_pid={root_pid:?})");

        let init = client
            .initialize_with_timeout(Duration::from_secs(30))
            .unwrap_or_else(|e| panic!("{tag} ACP initialize failed: {e}"));
        assert_eq!(init.protocol_version, 1);
        eprintln!(
            "[WO-205 LIVE {tag}] initialize ok: agent={:?} version={:?} loadSession={} image={:?}",
            init.agent_name,
            init.agent_version,
            init.supports_load_session,
            init.supports_image_prompt
        );

        let opened = client
            .session_new(&cwd_str, &[])
            .unwrap_or_else(|e| panic!("{tag} ACP session/new failed: {e}"));
        eprintln!(
            "[WO-205 LIVE {tag}] session/new ok: session_id={} current_model={:?} available_models={} current_mode={:?} config_options={}",
            opened.session_id,
            opened.current_model_id,
            opened.available_models.len(),
            opened
                .modes
                .as_ref()
                .and_then(|m| m.current_mode_id.as_deref()),
            opened.config_options.len()
        );

        after_session_new(&mut client, &opened);

        let prompt_text = format!("Reply with exactly: {expected_token}");
        let req_id = client
            .session_prompt_async(&opened.session_id, &prompt_text)
            .unwrap_or_else(|e| panic!("{tag} ACP session/prompt dispatch failed: {e}"));

        let mut assistant_text = String::new();
        let mut final_stop_reason: Option<String> = None;
        let mut final_error: Option<String> = None;
        let deadline = Instant::now() + Duration::from_secs(90);

        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match client
                .event_receiver()
                .recv_timeout(remaining.min(Duration::from_secs(2)))
            {
                Ok(AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::AgentText { text, .. },
                    ..
                }) => {
                    assistant_text.push_str(&text);
                }
                Ok(AgyEvent::ServerRequestRejected { method, reason, .. }) => {
                    eprintln!("[WO-205 LIVE {tag}] server request rejected: {method} ({reason})");
                }
                Ok(AgyEvent::PromptCompleted {
                    request_id,
                    stop_reason,
                    error,
                    usage,
                    ..
                }) if request_id == req_id => {
                    eprintln!(
                        "[WO-205 LIVE {tag}] PromptCompleted: stop_reason={stop_reason} error={:?} usage={:?}",
                        error.as_ref().map(|e| &e.message),
                        usage
                    );
                    final_stop_reason = Some(stop_reason);
                    final_error = error.map(|e| e.message);
                    break;
                }
                Ok(AgyEvent::TransportClosed {
                    reason,
                    recent_stderr,
                }) => {
                    let _ = client.shutdown(Duration::from_secs(5));
                    let _ = std::fs::remove_dir_all(cleanup_root);
                    panic!(
                        "{tag} ACP transport closed prematurely: {reason} | stderr={recent_stderr:?}"
                    );
                }
                Ok(_) => {}
                Err(flume::RecvTimeoutError::Timeout) => continue,
                Err(flume::RecvTimeoutError::Disconnected) => {
                    let _ = client.shutdown(Duration::from_secs(5));
                    let _ = std::fs::remove_dir_all(cleanup_root);
                    panic!("{tag} ACP event channel disconnected before PromptCompleted");
                }
            }
        }

        eprintln!(
            "[WO-205 LIVE {tag}] assistant_reply={:?}",
            assistant_text.trim()
        );

        let shutdown_res = client.shutdown(Duration::from_secs(5));
        let surviving_client_pids = client.alive_pids().expect("query client alive_pids");
        let surviving_job_pids = job.alive_pids().expect("query Job Object alive_pids");
        eprintln!(
            "[WO-205 LIVE {tag}] shutdown={shutdown_res:?} surviving_client_pids={surviving_client_pids:?} surviving_job_pids={surviving_job_pids:?}"
        );
        let _ = std::fs::remove_dir_all(cleanup_root);

        shutdown_res.unwrap_or_else(|e| panic!("clean {tag} ACP shutdown failed: {e}"));
        assert!(
            surviving_client_pids.is_empty(),
            "expected 0 surviving {tag} client PIDs after shutdown, found {surviving_client_pids:?}"
        );
        assert!(
            surviving_job_pids.is_empty(),
            "expected 0 surviving {tag} Job Object PIDs after shutdown, found {surviving_job_pids:?}"
        );
        assert!(
            final_error.is_none(),
            "unexpected {tag} ACP prompt error: {final_error:?}"
        );
        assert_eq!(
            final_stop_reason.as_deref(),
            Some("end_turn"),
            "expected {tag} stopReason == end_turn"
        );
        assert!(
            assistant_text.contains(expected_token),
            "expected {tag} assistant reply to contain {expected_token}, got: {:?}",
            assistant_text
        );
    }

    #[test]
    #[ignore = "Live Qwen Code ACP + pi-deepseek (magpie) end-to-end verification (WO-205)"]
    fn wo205_live_qwen_acp_pi_deepseek_roundtrip() {
        let (base_url, api_key) = wo205_load_local_magpie_provider();
        eprintln!("[WO-205 LIVE QWEN] magpie loaded (baseUrl={base_url}, apiKey=<redacted>)");

        let root = std::env::temp_dir().join(format!("p4d-wo205-live-qwen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let runtime_dir = root.join("runtime");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&runtime_dir).expect("create qwen runtime dir");
        std::fs::create_dir_all(&work_dir).expect("create qwen work dir");

        let launch_cfg = wo205_discover_or_probe_launch(HarnessKind::QwenCode)
            .with_cwd(&work_dir)
            .with_env("QWEN_HOME", root.to_string_lossy().to_string())
            .with_env("QWEN_RUNTIME_DIR", runtime_dir.to_string_lossy().to_string())
            .with_env("OPENAI_API_KEY", api_key)
            .with_env("OPENAI_BASE_URL", base_url)
            .with_env("OPENAI_MODEL", "group/deepseek-flash")
            .with_env("QWEN_MODEL", "group/deepseek-flash");

        wo205_run_live_acp_roundtrip(
            "QWEN",
            launch_cfg,
            &work_dir,
            &root,
            "P4D_WO205_QWEN_OK",
            |_client, _opened| {},
        );
    }

    #[test]
    #[ignore = "Live Kilo ACP + pi-deepseek (magpie) end-to-end verification (WO-205)"]
    fn wo205_live_kilo_acp_pi_deepseek_roundtrip() {
        let (base_url, api_key) = wo205_load_local_magpie_provider();
        eprintln!("[WO-205 LIVE KILO] magpie loaded (baseUrl={base_url}, apiKey=<redacted>)");

        let root = std::env::temp_dir().join(format!("p4d-wo205-live-kilo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        let config_dir = root.join("config");
        let cache_dir = root.join("cache");
        let state_dir = root.join("state");
        let work_dir = root.join("work");
        for d in [&data_dir, &config_dir, &cache_dir, &state_dir, &work_dir] {
            std::fs::create_dir_all(d).expect("create isolated kilo dir");
        }

        let target_model = "magpie/group/deepseek-flash";
        let kilo_config = json!({
            "$schema": "https://opencode.ai/config.json",
            "model": target_model,
            "provider": {
                "magpie": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Magpie",
                    "options": {
                        "baseURL": base_url,
                        "apiKey": api_key
                    },
                    "models": {
                        "group/deepseek-flash": {
                            "name": "DeepSeek Flash"
                        }
                    }
                }
            }
        });
        let kilo_cfg_dir = config_dir.join("kilo");
        std::fs::create_dir_all(&kilo_cfg_dir).expect("create config/kilo dir");
        std::fs::write(
            kilo_cfg_dir.join("kilo.json"),
            serde_json::to_string_pretty(&kilo_config).unwrap(),
        )
        .expect("write isolated kilo.json");

        let launch_cfg = wo205_discover_or_probe_launch(HarnessKind::Kilo)
            .with_cwd(&work_dir)
            .with_env("XDG_DATA_HOME", data_dir.to_string_lossy().to_string())
            .with_env("XDG_CONFIG_HOME", config_dir.to_string_lossy().to_string())
            .with_env("XDG_CACHE_HOME", cache_dir.to_string_lossy().to_string())
            .with_env("XDG_STATE_HOME", state_dir.to_string_lossy().to_string())
            .with_env("KILO_CONFIG_CONTENT", kilo_config.to_string());

        wo205_run_live_acp_roundtrip(
            "KILO",
            launch_cfg,
            &work_dir,
            &root,
            "P4D_WO205_KILO_OK",
            |client, opened| {
                if opened.current_model_id.as_deref() != Some(target_model) {
                    let _ = client.session_set_config_option(
                        &opened.session_id,
                        "model",
                        target_model,
                    );
                }
            },
        );
    }

    #[test]
    #[ignore = "Live OMP ACP + pi-deepseek (magpie) end-to-end verification (WO-205)"]
    fn wo205_live_omp_acp_pi_deepseek_roundtrip() {
        let (base_url, api_key) = wo205_load_local_magpie_provider();
        eprintln!("[WO-205 LIVE OMP] magpie loaded (baseUrl={base_url}, apiKey=<redacted>)");

        let root = std::env::temp_dir().join(format!("p4d-wo205-live-omp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions_dir = root.join("sessions");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&sessions_dir).expect("create omp sessions dir");
        std::fs::create_dir_all(&work_dir).expect("create omp work dir");

        let models_yml = format!(
            concat!(
                "providers:\n",
                "  magpie:\n",
                "    baseUrl: \"{base_url}\"\n",
                "    api: openai-completions\n",
                "    apiKey: \"{api_key}\"\n",
                "    authHeader: true\n",
                "    compat:\n",
                "      supportsStore: false\n",
                "      supportsDeveloperRole: false\n",
                "      supportsReasoningEffort: true\n",
                "      thinkingFormat: openai\n",
                "      supportsUsageInStreaming: true\n",
                "    models:\n",
                "      - id: \"group/deepseek-flash\"\n",
                "        name: \"DeepSeek Flash\"\n",
                "        reasoning: true\n",
                "        input: [text, image]\n",
                "        contextWindow: 1000000\n",
                "        maxTokens: 100000\n"
            ),
            base_url = base_url,
            api_key = api_key
        );
        std::fs::write(root.join("models.yml"), models_yml).expect("write isolated omp models.yml");

        let mut launch_cfg = wo205_discover_or_probe_launch(HarnessKind::Omp)
            .with_cwd(&work_dir)
            .with_env("PI_CODING_AGENT_DIR", root.to_string_lossy().to_string());
        launch_cfg.args.push("--model".to_string());
        launch_cfg.args.push("magpie/group/deepseek-flash".to_string());
        launch_cfg.args.push("--session-dir".to_string());
        launch_cfg
            .args
            .push(sessions_dir.to_string_lossy().to_string());

        wo205_run_live_acp_roundtrip(
            "OMP",
            launch_cfg,
            &work_dir,
            &root,
            "P4D_WO205_OMP_OK",
            |_client, _opened| {},
        );
    }

    #[test]
    #[ignore = "Live Cline ACP + pi-deepseek (magpie) end-to-end verification (WO-205)"]
    fn wo205_live_cline_acp_pi_deepseek_roundtrip() {
        let (base_url, api_key) = wo205_load_local_magpie_provider();
        eprintln!("[WO-205 LIVE CLINE] magpie loaded (baseUrl={base_url}, apiKey=<redacted>)");

        let root =
            std::env::temp_dir().join(format!("p4d-wo205-live-cline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let settings_dir = root.join("data").join("settings");
        let work_dir = root.join("work");
        std::fs::create_dir_all(&settings_dir).expect("create isolated cline settings dir");
        std::fs::create_dir_all(&work_dir).expect("create isolated cline work dir");

        let providers_json = json!({
            "version": 1,
            "lastUsedProvider": "openai-compatible",
            "modes": {},
            "providers": {
                "openai-compatible": {
                    "settings": {
                        "provider": "openai-compatible",
                        "apiKey": api_key,
                        "model": "group/deepseek-flash",
                        "baseUrl": base_url
                    },
                    "updatedAt": "2027-01-01T00:00:00.000Z",
                    "tokenSource": "manual"
                }
            }
        });
        std::fs::write(
            settings_dir.join("providers.json"),
            serde_json::to_string_pretty(&providers_json).unwrap(),
        )
        .expect("write isolated cline providers.json");

        let launch_cfg = wo205_discover_or_probe_launch(HarnessKind::Cline)
            .with_cwd(&work_dir)
            .with_env("CLINE_DIR", root.to_string_lossy().to_string())
            .with_env("CLINE_PROVIDER", "openai-compatible")
            .with_env("CLINE_API_KEY", api_key)
            .with_env("CLINE_BASE_URL", &base_url)
            .with_env("OPENAI_BASE_URL", &base_url);

        wo205_run_live_acp_roundtrip(
            "CLINE",
            launch_cfg,
            &work_dir,
            &root,
            "P4D_WO205_CLINE_OK",
            |client, opened| {
                let updated = client
                    .session_set_config_option(
                        &opened.session_id,
                        "model",
                        "group/deepseek-flash",
                    )
                    .expect("override Cline model to group/deepseek-flash via session/set_config_option");
                eprintln!(
                    "[WO-205 LIVE CLINE] session_set_config_option(model, group/deepseek-flash) ok (configOptions={})",
                    updated.len()
                );
            },
        );
    }

    #[test]
    fn wo211a_p1_r15_01_session_load_separates_pre_and_post_response_config_updates() {
        use std::io::{BufRead as _, BufReader, Write as _};

        let (c2s_read, c2s_write) = std::io::pipe().expect("r15-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r15-01 s2c pipe");

        let make_opts = |m: &str, t: &str| {
            json!([
                {
                    "id": "model",
                    "name": "Model",
                    "category": "model",
                    "type": "select",
                    "currentValue": m,
                    "options": [
                        { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                        { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                    ]
                },
                {
                    "id": "thought_level",
                    "name": "Thought Level",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": t,
                    "options": [
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" }
                    ]
                }
            ])
        };

        let server_thread = thread::spawn(move || {
            let mut reader = BufReader::new(c2s_read);
            let mut writer = s2c_write;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let id = v.get("id").cloned().unwrap_or(Value::Null);
                let method = v.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "session/load" {
                    let sid = v
                        .get("params")
                        .and_then(|p| p.get("sessionId"))
                        .and_then(Value::as_str)
                        .unwrap_or("sess-r15-01")
                        .to_string();
                    // Write pre-response historical ConfigUpdate, formal session/load response
                    // (Pro + Medium), AND immediately following post-response live ConfigUpdate
                    // (Flash + High) + ModeUpdate (plan) in a SINGLE burst before flushing!
                    let burst = [
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "config_option_update",
                                    "configOptions": make_opts("gemini-3-flash", "medium")
                                }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "models": {
                                    "currentModelId": "gemini-3-pro",
                                    "availableModels": [
                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                        { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                    ]
                                },
                                "modes": { "currentModeId": "default", "availableModes": [] },
                                "configOptions": make_opts("gemini-3-pro", "medium")
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "config_option_update",
                                    "configOptions": make_opts("gemini-3-flash", "high")
                                }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "current_mode_update",
                                    "currentModeId": "plan"
                                }
                            }
                        }),
                    ];
                    for msg in burst {
                        writeln!(writer, "{msg}").unwrap();
                    }
                    writer.flush().unwrap();
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let loaded = client
            .session_load("sess-r15-01", "D:\\ws", &[])
            .expect("session/load must succeed");

        assert_eq!(loaded.current_model_id.as_deref(), Some("gemini-3-pro"));
        // Pre-response bucket (`retained_events`) MUST contain ONLY the pre-response stale
        // `ConfigUpdate(Flash + Medium)` and ZERO post-response live updates (`Flash + High`
        // or `ModeUpdate(plan)`).
        assert_eq!(
            loaded.retained_events.len(),
            1,
            "retained_events must contain strictly the 1 pre-response notification: {:?}",
            loaded.retained_events
        );
        assert!(matches!(
            &loaded.retained_events[0],
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ConfigUpdate { config_options },
                ..
            } if config_options.iter().any(|o| o.id == "model" && o.current_value == "gemini-3-flash")
                && config_options.iter().any(|o| o.id == "thought_level" && o.current_value == "medium")
        ));

        // Post-response live `ConfigUpdate(Flash + High)` and `ModeUpdate(plan)` MUST remain on
        // the normal live `event_receiver()` channel in FIFO order!
        let ev1 = client
            .event_receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("post-response live ConfigUpdate must arrive on normal event channel");
        assert!(matches!(
            ev1,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ConfigUpdate { ref config_options },
                ..
            } if config_options.iter().any(|o| o.id == "model" && o.current_value == "gemini-3-flash")
                && config_options.iter().any(|o| o.id == "thought_level" && o.current_value == "high")
        ));
        let ev2 = client
            .event_receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("post-response live ModeUpdate must arrive on normal event channel");
        assert!(matches!(
            ev2,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ModeUpdate { ref current_mode_id },
                ..
            } if current_mode_id == "plan"
        ));

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        let _ = server_thread.join();
    }

    #[test]
    fn drain_queued_events_excluding_mode_updates_drops_only_mode_updates() {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, mut s2c_write) = std::io::pipe().expect("s2c pipe");

        let server_thread = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    line.clear();
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) == Some("session/load") {
                    let id = msg["id"].clone();
                    let sid = msg["params"]["sessionId"]
                        .as_str()
                        .unwrap_or("sess-r16-01")
                        .to_string();
                    let burst = [
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "modes": { "currentModeId": "plan" }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "current_mode_update",
                                    "currentModeId": "plan"
                                }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "session_info_update",
                                    "title": "Preserved Non-Mode Event"
                                }
                            }
                        }),
                    ];
                    for frame in burst {
                        writeln!(s2c_write, "{frame}").unwrap();
                    }
                    s2c_write.flush().unwrap();
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let _ = client
            .session_load("sess-r16-01", "D:\\ws", &[])
            .expect("session/load must succeed");

        let deadline = Instant::now() + Duration::from_secs(2);
        while client.event_receiver().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.event_receiver().len(), 2);

        let kept = client.drain_queued_events_excluding_mode_updates();
        assert_eq!(kept.len(), 1, "only non-ModeUpdate event must be kept: {kept:?}");
        assert!(matches!(
            &kept[0],
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::SessionInfo { title: Some(t) },
                ..
            } if t == "Preserved Non-Mode Event"
        ));
        assert!(client.event_receiver().is_empty());

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        let _ = server_thread.join();
    }

    #[test]
    fn drain_queued_events_excluding_config_updates_drops_only_config_updates() {
        let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
        let (s2c_read, mut s2c_write) = std::io::pipe().expect("s2c pipe");

        let server_thread = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    line.clear();
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) == Some("session/load") {
                    let id = msg["id"].clone();
                    let sid = msg["params"]["sessionId"]
                        .as_str()
                        .unwrap_or("sess-r18-02")
                        .to_string();
                    let burst = [
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "modes": { "currentModeId": "default" }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "config_option_update",
                                    "configOptions": [{
                                        "id": "model",
                                        "name": "Model",
                                        "category": "model",
                                        "type": "select",
                                        "currentValue": "gemini-3-pro",
                                        "options": [
                                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" }
                                        ]
                                    }]
                                }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "current_mode_update",
                                    "currentModeId": "plan"
                                }
                            }
                        }),
                        json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "session_info_update",
                                    "title": "Preserved FIFO Title"
                                }
                            }
                        }),
                    ];
                    for frame in burst {
                        writeln!(s2c_write, "{frame}").unwrap();
                    }
                    s2c_write.flush().unwrap();
                }
                line.clear();
            }
        });

        let mut client = AgyClient::from_io(s2c_read, c2s_write);
        let _ = client
            .session_load("sess-r18-02", "D:\\ws", &[])
            .expect("session/load must succeed");

        let deadline = Instant::now() + Duration::from_secs(2);
        while client.event_receiver().len() < 3 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.event_receiver().len(), 3);

        let kept = client.drain_queued_events_excluding_config_updates();
        assert_eq!(
            kept.len(),
            2,
            "stale ConfigUpdate must be dropped while ModeUpdate + SessionInfo stay in FIFO order: {kept:?}"
        );
        assert!(matches!(
            &kept[0],
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ModeUpdate { current_mode_id },
                ..
            } if current_mode_id == "plan"
        ));
        assert!(matches!(
            &kept[1],
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::SessionInfo { title: Some(t) },
                ..
            } if t == "Preserved FIFO Title"
        ));
        assert!(client.event_receiver().is_empty());

        client.shutdown(Duration::from_secs(2)).expect("shutdown");
        let _ = server_thread.join();
    }

    #[test]
    fn will_send_rpc_for_session_set_mode_skips_launch_arg_skip_mode() {
        let spawn_mock_for_modes = |harness: HarnessKind, available_modes: Value| {
            let (c2s_read, c2s_write) = std::io::pipe().expect("c2s pipe");
            let (s2c_read, mut s2c_write) = std::io::pipe().expect("s2c pipe");
            let server_thread = thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                        line.clear();
                        continue;
                    };
                    if msg.get("method").and_then(Value::as_str) == Some("session/load") {
                        let id = msg["id"].clone();
                        let sid = msg["params"]["sessionId"]
                            .as_str()
                            .unwrap_or("sess-r17-01")
                            .to_string();
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "sessionId": sid,
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": available_modes,
                                }
                            }
                        });
                        writeln!(s2c_write, "{resp}").unwrap();
                        s2c_write.flush().unwrap();
                    }
                    line.clear();
                }
            });
            let client = AgyClient::from_io_for_harness(harness, s2c_read, c2s_write);
            let _ = client
                .session_load("sess-r17-01", "D:\\ws", &[])
                .expect("session/load");
            (client, server_thread)
        };

        // Agy without native skip mode advertised -> launch-arg skip mode sends ZERO RPCs.
        let (mut agy_no_native_skip, t1) = spawn_mock_for_modes(
            HarnessKind::Agy,
            json!([
                { "id": "default", "name": "Default" },
                { "id": "plan", "name": "Plan" }
            ]),
        );
        assert!(
            !agy_no_native_skip
                .will_send_rpc_for_session_set_mode(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        assert!(agy_no_native_skip.will_send_rpc_for_session_set_mode("default"));
        assert!(agy_no_native_skip.will_send_rpc_for_session_set_mode("plan"));
        agy_no_native_skip.shutdown(Duration::from_secs(2)).unwrap();
        let _ = t1.join();

        // Agy advertising native skip mode -> will dispatch a real `session/set_mode` RPC.
        let (mut agy_native_skip, t2) = spawn_mock_for_modes(
            HarnessKind::Agy,
            json!([
                { "id": "default", "name": "Default" },
                { "id": "plan", "name": "Plan" },
                { "id": "dangerously_skip_permissions", "name": "Dangerously Skip Permissions" }
            ]),
        );
        assert!(
            agy_native_skip
                .will_send_rpc_for_session_set_mode(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        agy_native_skip.shutdown(Duration::from_secs(2)).unwrap();
        let _ = t2.join();

        // Non-Agy ACP (OpenCode): rejects skip mode locally (0 RPCs), sends RPCs for normal modes.
        let (mut opencode, t3) = spawn_mock_for_modes(
            HarnessKind::OpenCode,
            json!([
                { "id": "build", "name": "Build" },
                { "id": "plan", "name": "Plan" }
            ]),
        );
        assert!(
            !opencode
                .will_send_rpc_for_session_set_mode(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
        );
        assert!(opencode.will_send_rpc_for_session_set_mode("build"));
        assert!(opencode.will_send_rpc_for_session_set_mode("plan"));
        opencode.shutdown(Duration::from_secs(2)).unwrap();
        let _ = t3.join();
    }
}
