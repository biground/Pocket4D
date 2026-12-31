//! Sideband `dsh-predict`-style composer prediction runtime (`WO-166`) plus legacy SB1 filtering.
//!
//! Hard invariants:
//! - **Zero main-session pollution**: sideband predictions run in ephemeral no-tool/no-MCP
//!   subprocesses (never writing `transcript_items`, never touching active main sessions, and
//!   never mutating Agy main-session system prompt overrides).
//! - **Strict accounting isolation**: every completed prediction call (hit or empty) persists
//!   usage exclusively to `composer_prediction_usage`, never to `usage_events`.
//! - **Legacy read-only compatibility**: `TurnPrediction` & `FilteredText` still sanitize any
//!   stray `⟦SB1:...⟧` markers from historical streams while new turns NEVER inject `[SB1]`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::*;
use crate::context::CapabilityProfile;
use crate::harness::agy::AGY_CLI_DISABLE_AUTO_UPDATE_ENV;
use crate::harness::apply_sanitized_harness_env;
use crate::harness::codex::CodexModelInfo;
use crate::harness::pi::parse_pi_token_usage;
#[cfg(test)]
use crate::model::next_prompts::eligible;
use crate::model::next_prompts::{
    DEFAULT_PREDICTION_MAX_CONTEXT_MESSAGES, DEFAULT_PREDICTION_MAX_MESSAGE_CHARS,
    DEFAULT_PREDICTION_MAX_SUGGESTION_CHARS, DEFAULT_PREDICTION_TIMEOUT_MS, FilterResult,
    PredictionCacheKey, PredictionResultCache, build_prediction_system_prompt,
    build_prediction_transcript, clean_prediction_suggestion, sideband_prediction_eligible,
};
use crate::process::{
    ManagedProcessTree, discover_agy_binary, discover_codex_binary, discover_pi_binary,
};
use crate::usage_analytics::{ComposerPredictionUsageRecord, record_composer_prediction_usage};

/// Hard wall-clock timeout for one sideband composer prediction invocation (`WO-166`).
const PREDICTION_TIMEOUT: Duration = Duration::from_millis(DEFAULT_PREDICTION_TIMEOUT_MS);
/// Maximum stdout bytes accepted from one sideband prediction process (512 KiB).
const MAX_PREDICTION_STDOUT_BYTES: usize = 512 * 1024;
/// Maximum single stdout line bytes accepted before bailing (256 KiB).
const MAX_PREDICTION_LINE_BYTES: usize = 256 * 1024;
/// Maximum stderr bytes drained for clean EOF without memory bloat (16 KiB).
const MAX_PREDICTION_STDERR_BYTES: usize = 16 * 1024;
/// Safe UTF-8 prompt byte cap for inline `agy --print <prompt>` (well below Windows 32K CreateProcess limit).
const MAX_AGY_PREDICTION_PROMPT_BYTES: usize = 20 * 1024;
/// Number of recent transcript items fetched from SQLite before extracting tail 8 messages.
const PREDICTION_TRANSCRIPT_FETCH_LIMIT: usize = 48;

pub(super) fn clean_harness_text(text: &str) -> String {
    if !text.contains('⟦') {
        return text.to_owned();
    }
    sanitize_complete(&strip_prediction_instruction(text), None).visible_text
}

#[derive(Default)]
pub(super) struct FilteredText {
    filter: PredictionFilter,
    pub visible: String,
    pub final_answer: bool,
}

impl FilteredText {
    pub fn push(&mut self, delta: &str) -> String {
        let visible = self.filter.push(delta);
        // A whitespace-only prefix must not create an empty streaming assistant row.
        let waiting_for_body = self.visible.trim_start().is_empty();
        self.visible.push_str(&visible);
        if waiting_for_body && !visible.is_empty() {
            if visible.trim().is_empty() {
                return String::new();
            }
            return self.visible.clone();
        }
        visible
    }

    pub fn take_unfinished_frame(&mut self) -> Option<PredictionFilter> {
        self.filter
            .has_unfinished_frame()
            .then(|| std::mem::take(&mut self.filter))
    }

    pub fn finish(mut self, nonce: Option<&str>) -> FilterResult {
        let mut result = self.filter.finish(nonce);
        self.visible.push_str(&result.visible_text);
        result.visible_text = self.visible;
        result
    }
}

#[derive(Default)]
pub(super) struct TurnPrediction {
    request: Option<PredictionRequest>,
    candidates: Vec<String>,
    latest: Option<String>,
    pub messages: HashMap<String, FilteredText>,
}

impl TurnPrediction {
    pub fn new(request: Option<PredictionRequest>) -> Self {
        Self {
            request,
            ..Self::default()
        }
    }

    pub fn disable(&mut self) {
        self.request = None;
        self.invalidate();
    }

    pub fn invalidate(&mut self) {
        self.candidates.clear();
        self.latest = None;
    }

    pub fn start(&mut self, id: &str, final_answer: bool) {
        self.invalidate();
        self.latest = Some(id.to_owned());
        self.messages.entry(id.to_owned()).or_default().final_answer = final_answer;
    }

    pub fn push(&mut self, id: &str, text: &str) -> (String, bool) {
        if !self.messages.contains_key(id) {
            self.start(id, false);
        }
        let message = self.messages.get_mut(id).expect("started message");
        let delta = message.push(text);
        let pending = self.latest.as_deref() == Some(id) && message.filter.tail_pending();
        (delta, pending)
    }

    /// TextEnd can replace the deltas and still be superseded by MessageEnd.
    pub fn replace(&mut self, id: &str, text: &str) -> bool {
        self.messages.remove(id);
        self.push(id, text).1
    }

    pub fn complete(&mut self, id: &str, full: Option<&str>, accept: bool) -> String {
        let message = self.messages.remove(id);
        let current = self.latest.as_deref() == Some(id) || message.is_none();
        let nonce = self.request.as_ref().map(|req| req.nonce.as_str());
        let result = if let Some(full) = full.filter(|s| !s.is_empty()) {
            sanitize_complete(full, nonce)
        } else {
            message.unwrap_or_default().finish(nonce)
        };
        if current {
            self.invalidate();
            if accept {
                self.candidates = result.candidates;
            }
        }
        result.visible_text
    }
}

pub(super) struct ActiveComposerPredictionTask {
    pub(super) request_id: u64,
    pub(super) last_item_seq: i64,
    pub(super) harness: HarnessKind,
    pub(super) model_id: Option<String>,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) handle: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct ComposerPredictorRuntime {
    pub(super) next_request_id: u64,
    pub(super) cache: PredictionResultCache,
    pub(super) active_by_thread: HashMap<String, ActiveComposerPredictionTask>,
    pub(super) finished_workers: Vec<JoinHandle<()>>,
}

/// Resolved ephemeral CLI command specification for one sideband composer prediction (`WO-166`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PredictionCliSpec {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) extra_env: Vec<(String, String)>,
    pub(crate) prompt_via_stdin: bool,
}

/// Parsed reply text and real token usage extracted from one ephemeral CLI run (`WO-166`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPredictionOutput {
    pub(crate) raw_text: String,
    pub(crate) reported_model_id: Option<String>,
    pub(crate) reported_provider: Option<String>,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_write_tokens: u64,
    pub(crate) cost_micros_override: Option<u64>,
}

fn is_windows_batch_shim(program: &Path) -> bool {
    program
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

fn validate_prediction_model_id(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(model) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if model.starts_with('-')
        || model.contains(['\0', '\r', '\n', '&', '|', '<', '>', '%', '^', '!', '"'])
    {
        return Err("无效的预测模型标识".to_string());
    }
    Ok(Some(model.to_string()))
}

fn lowest_codex_reasoning_effort(
    catalog: &[CodexModelInfo],
    model_id: Option<&str>,
) -> &'static str {
    let matched = match model_id {
        Some(target) => catalog
            .iter()
            .find(|m| m.model.eq_ignore_ascii_case(target) || m.id.eq_ignore_ascii_case(target)),
        None => catalog
            .iter()
            .find(|m| m.is_default)
            .or_else(|| catalog.first()),
    };
    if let Some(info) = matched {
        for candidate in &info.supported_reasoning_efforts {
            if candidate.eq_ignore_ascii_case("none") || candidate.eq_ignore_ascii_case("off") {
                return "none";
            }
        }
        for candidate in &info.supported_reasoning_efforts {
            if candidate.eq_ignore_ascii_case("minimal") {
                return "minimal";
            }
        }
    }
    "low"
}

pub(crate) fn resolve_prediction_cli_spec(
    harness: HarnessKind,
    model_id: Option<&str>,
    prompt: &str,
    codex_mode: &CoreCodexMode,
    codex_catalog: &[CodexModelInfo],
    pi_mode: &CorePiMode,
    agy_mode: &CoreAgyMode,
) -> Result<PredictionCliSpec, String> {
    let model = validate_prediction_model_id(model_id)?;
    match harness {
        HarnessKind::Pi => {
            let (program, mut extra_env) = match pi_mode {
                CorePiMode::Disabled => {
                    return Err("Pi 引擎未启用，无法执行输入框预测".to_string());
                }
                CorePiMode::AutoDiscover { override_path } => {
                    let bin = discover_pi_binary(override_path.as_deref())
                        .ok_or_else(|| "未在本机找到 pi 可执行文件".to_string())?;
                    (bin, Vec::new())
                }
                CorePiMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
            };
            if !extra_env.iter().any(|(k, _)| k == "PI_SKIP_VERSION_CHECK") {
                extra_env.push(("PI_SKIP_VERSION_CHECK".to_string(), "1".to_string()));
            }
            if !extra_env.iter().any(|(k, _)| k == "PI_TELEMETRY") {
                extra_env.push(("PI_TELEMETRY".to_string(), "0".to_string()));
            }
            let mut args = vec![
                "--print".to_string(),
                "--mode".to_string(),
                "json".to_string(),
                "--no-session".to_string(),
                "--no-tools".to_string(),
                "--no-mcp".to_string(),
                "--no-extensions".to_string(),
                "--no-skills".to_string(),
                "--no-context-files".to_string(),
                "--no-prompt-templates".to_string(),
                "--thinking".to_string(),
                "off".to_string(),
            ];
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            Ok(PredictionCliSpec {
                program,
                args,
                extra_env,
                prompt_via_stdin: true,
            })
        }
        HarnessKind::Codex => {
            let (program, extra_env) = match codex_mode {
                CoreCodexMode::Disabled => {
                    return Err("Codex 引擎未启用，无法执行输入框预测".to_string());
                }
                CoreCodexMode::AutoDiscover { override_path } => {
                    let bin = discover_codex_binary(override_path.as_deref())
                        .ok_or_else(|| "未在本机找到 codex 可执行文件".to_string())?;
                    (bin, Vec::new())
                }
                CoreCodexMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
            };
            let effort = lowest_codex_reasoning_effort(codex_catalog, model.as_deref());
            let mut args = vec![
                "exec".to_string(),
                "--ephemeral".to_string(),
                "--skip-git-repo-check".to_string(),
                "--sandbox".to_string(),
                "read-only".to_string(),
                "-c".to_string(),
                "mcp_servers={}".to_string(),
                "-c".to_string(),
                format!("model_reasoning_effort=\"{effort}\""),
                "--json".to_string(),
                "--color".to_string(),
                "never".to_string(),
            ];
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m);
            }
            args.push("-".to_string());
            Ok(PredictionCliSpec {
                program,
                args,
                extra_env,
                prompt_via_stdin: true,
            })
        }
        HarnessKind::OpenCode
        | HarnessKind::QwenCode
        | HarnessKind::Kilo
        | HarnessKind::Omp
        | HarnessKind::Cline => Err(format!(
            "{} 暂不支持旁路输入框预测模式",
            harness.label()
        )),
        HarnessKind::Agy => {
            let (program, mut extra_env) = match agy_mode {
                CoreAgyMode::Disabled => {
                    return Err("agy 引擎未启用，无法执行输入框预测".to_string());
                }
                CoreAgyMode::AutoDiscover { override_path } => {
                    let bin = discover_agy_binary(override_path.as_deref())
                        .ok_or_else(|| "未在本机找到 agy 可执行文件".to_string())?;
                    (bin, Vec::new())
                }
                CoreAgyMode::CustomLaunch(cfg) => (cfg.program.clone(), cfg.env.clone()),
            };
            if is_windows_batch_shim(&program) {
                return Err("agy 预测不支持 .cmd/.bat 批处理脚本".to_string());
            }
            if !extra_env
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(AGY_CLI_DISABLE_AUTO_UPDATE_ENV))
            {
                extra_env.push((
                    AGY_CLI_DISABLE_AUTO_UPDATE_ENV.to_string(),
                    "true".to_string(),
                ));
            }
            let mut args = vec![
                "--mode".to_string(),
                "plan".to_string(),
                "--sandbox".to_string(),
                "--no-server".to_string(),
                "--disable-slash-commands".to_string(),
                "--effort".to_string(),
                "low".to_string(),
                "--print-timeout".to_string(),
                "20s".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
            ];
            if let Some(m) = model.as_deref() {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            for dir in crate::harness::agy::resolve_agy_additional_dirs_for_model(model.as_deref()) {
                args.push("--add-dir".to_string());
                args.push(dir);
            }
            let (bounded_prompt, _) = truncate_utf8_bytes(prompt, MAX_AGY_PREDICTION_PROMPT_BYTES);
            args.push("--print".to_string());
            args.push(bounded_prompt.to_string());
            Ok(PredictionCliSpec {
                program,
                args,
                extra_env,
                prompt_via_stdin: false,
            })
        }
    }
}

fn build_prediction_command(spec: &PredictionCliSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    if spec.prompt_via_stdin {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.current_dir(std::env::temp_dir());
    apply_sanitized_harness_env(&mut cmd, &spec.extra_env);
    cmd.env_remove(ENV_P4D_CONTROL_PIPE)
        .env_remove(ENV_P4D_SESSION_TOKEN)
        .env_remove(ENV_P4D_CLI_PATH)
        .env_remove(ENV_P4D_PARENT_PID)
        .env_remove(ENV_SB_CONTROL_PIPE)
        .env_remove(ENV_SB_SESSION_TOKEN)
        .env_remove(ENV_SB_CLI_PATH)
        .env_remove(ENV_SB_PARENT_PID)
        .env_remove(ENV_WORKBENCH_CONTROL_PIPE)
        .env_remove(ENV_WORKBENCH_SESSION_TOKEN)
        .env_remove(ENV_WORKBENCH_CLI_PATH)
        .env_remove(ENV_WORKBENCH_PARENT_PID);
    cmd
}

fn non_empty_str_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k)?.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn u64_field(v: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| v.get(*k)?.as_u64())
}

fn extract_content_blocks_text(content: &Value) -> Option<String> {
    if let Some(s) = content.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_owned());
    }
    let arr = content.as_array()?;
    let mut joined = String::new();
    for block in arr {
        let btype = block.get("type").and_then(Value::as_str).unwrap_or("text");
        if matches!(btype, "text" | "output_text")
            && let Some(t) = block.get("text").and_then(Value::as_str)
        {
            joined.push_str(t);
        }
    }
    (!joined.trim().is_empty()).then_some(joined)
}

fn parse_pi_prediction_output(stdout: &str) -> ParsedPredictionOutput {
    let mut out = ParsedPredictionOutput::default();
    let mut saw_json = false;
    let mut delta_text = String::new();
    let mut final_text: Option<String> = None;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        saw_json = true;
        let kind = val.get("type").and_then(Value::as_str).unwrap_or_default();

        if kind == "text_delta"
            && let Some(d) = val.get("delta").and_then(Value::as_str)
        {
            delta_text.push_str(d);
        } else if kind == "message_update"
            && let Some(ev) = val.get("assistantMessageEvent")
            && ev.get("type").and_then(Value::as_str) == Some("text_delta")
            && let Some(d) = ev.get("delta").and_then(Value::as_str)
        {
            delta_text.push_str(d);
        }

        let msg_opt = val.get("message").or_else(|| {
            if kind == "agent_end" {
                val.get("messages").and_then(Value::as_array).and_then(|arr| {
                    arr.iter()
                        .rev()
                        .find(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
                })
            } else {
                None
            }
        });
        if let Some(msg) = msg_opt {
            let role = msg.get("role").and_then(Value::as_str);
            if role.is_none() || role == Some("assistant") {
                if let Some(m) = non_empty_str_field(msg, &["model", "modelId"]) {
                    out.reported_model_id = Some(m.to_owned());
                }
                if let Some(p) = non_empty_str_field(msg, &["provider"]) {
                    out.reported_provider = Some(p.to_owned());
                }
                if let Some(content) = msg.get("content")
                    && let Some(text) = extract_content_blocks_text(content)
                {
                    final_text = Some(text);
                }
                if let Some(usage_val) = msg.get("usage")
                    && let Some(parsed) = parse_pi_token_usage(usage_val)
                {
                    out.input_tokens = parsed.input_tokens;
                    out.output_tokens = parsed.output_tokens;
                    out.cache_read_tokens = parsed.cache_read_tokens;
                    out.cache_write_tokens = parsed.cache_write_tokens;
                    out.cost_micros_override = parsed.cost_micros;
                }
            }
        }
        if let Some(usage_val) = val.get("usage")
            && let Some(parsed) = parse_pi_token_usage(usage_val)
        {
            out.input_tokens = parsed.input_tokens;
            out.output_tokens = parsed.output_tokens;
            out.cache_read_tokens = parsed.cache_read_tokens;
            out.cache_write_tokens = parsed.cache_write_tokens;
            if parsed.cost_micros.is_some() {
                out.cost_micros_override = parsed.cost_micros;
            }
        }
    }

    if saw_json {
        out.raw_text = final_text.unwrap_or(delta_text);
    } else {
        out.raw_text = stdout.to_owned();
    }
    out
}

fn parse_codex_prediction_output(stdout: &str) -> ParsedPredictionOutput {
    let mut out = ParsedPredictionOutput::default();
    let mut saw_json = false;
    let mut delta_text = String::new();
    let mut final_text: Option<String> = None;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        saw_json = true;
        let kind = val.get("type").and_then(Value::as_str).unwrap_or_default();
        if let Some(m) = non_empty_str_field(&val, &["model", "model_id"])
            .or_else(|| val.get("payload").and_then(|p| non_empty_str_field(p, &["model"])))
        {
            out.reported_model_id = Some(m.to_owned());
        }

        if matches!(kind, "item.completed" | "item.updated")
            && let Some(item) = val.get("item")
            && matches!(
                item.get("type").and_then(Value::as_str),
                Some("agent_message" | "assistant_message" | "message")
            )
        {
            if let Some(t) = item.get("text").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                final_text = Some(t.to_owned());
            } else if let Some(c) = item.get("content")
                && let Some(t) = extract_content_blocks_text(c)
            {
                final_text = Some(t);
            }
        } else if matches!(kind, "item.delta" | "agent_message_delta")
            && let Some(d) = val.get("delta").and_then(Value::as_str)
        {
            delta_text.push_str(d);
        }

        let usage_opt = val.get("usage").or_else(|| {
            val.get("payload")
                .and_then(|p| p.get("info"))
                .and_then(|info| {
                    info.get("last_token_usage")
                        .or_else(|| info.get("total_token_usage"))
                        .or_else(|| info.get("usage"))
                })
        });
        if let Some(u) = usage_opt {
            let raw_in = u64_field(u, &["input_tokens", "input", "inputTokens"]).unwrap_or(0);
            let cache_read = u64_field(
                u,
                &["cached_input_tokens", "cache_read_tokens", "cacheRead"],
            )
            .unwrap_or(0);
            let cache_write = u64_field(u, &["cache_write_tokens", "cacheWrite"]).unwrap_or(0);
            let output = u64_field(u, &["output_tokens", "output", "outputTokens"]).unwrap_or(0);
            if raw_in > 0 || cache_read > 0 || cache_write > 0 || output > 0 {
                // Codex `input_tokens` includes cached input tokens; store uncached input honestly.
                out.input_tokens = raw_in.saturating_sub(cache_read.saturating_add(cache_write));
                out.cache_read_tokens = cache_read;
                out.cache_write_tokens = cache_write;
                out.output_tokens = output;
            }
        }
    }

    if saw_json {
        out.raw_text = final_text.unwrap_or(delta_text);
    } else {
        out.raw_text = stdout.to_owned();
    }
    out
}

fn parse_agy_prediction_output(stdout: &str) -> ParsedPredictionOutput {
    let mut out = ParsedPredictionOutput::default();
    let mut saw_json = false;
    let mut delta_text = String::new();
    let mut result_fallback: Option<String> = None;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        saw_json = true;
        let event = val
            .get("event")
            .or_else(|| val.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        if let Some(m) = non_empty_str_field(&val, &["model", "model_id", "modelId"]).or_else(|| {
            val.get("result")
                .and_then(|r| non_empty_str_field(r, &["model", "model_id", "modelId"]))
        }) {
            out.reported_model_id = Some(m.to_owned());
        }

        if let Some(delta) = val.get("delta").and_then(Value::as_str)
            && !delta.is_empty()
        {
            delta_text.push_str(delta);
        } else if let Some(delta) = val
            .get("delta")
            .and_then(|d| d.get("text"))
            .and_then(Value::as_str)
            && !delta.is_empty()
        {
            delta_text.push_str(delta);
        } else if matches!(
            event,
            "text" | "text_delta" | "agent_message_chunk" | "assistant_delta" | "output"
        ) && let Some(text) = val
            .get("text")
            .or_else(|| val.get("content"))
            .and_then(Value::as_str)
        {
            delta_text.push_str(text);
        } else if matches!(event, "message" | "assistant") {
            if let Some(text) = val
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                delta_text.push_str(text);
            } else if let Some(content) = val.get("content")
                && let Some(text) = extract_content_blocks_text(content)
            {
                delta_text.push_str(&text);
            }
        } else if matches!(event, "result" | "final") {
            let fallback = val
                .get("result")
                .and_then(|r| {
                    r.as_str()
                        .or_else(|| r.get("text").and_then(Value::as_str))
                        .or_else(|| r.get("output").and_then(Value::as_str))
                        .or_else(|| r.get("response").and_then(Value::as_str))
                })
                .or_else(|| val.get("text").and_then(Value::as_str))
                .or_else(|| val.get("response").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(text) = fallback {
                result_fallback = Some(text.to_owned());
            }
        }

        let usage_obj = val
            .get("usage")
            .or_else(|| val.get("usageMetadata"))
            .or_else(|| val.get("result").and_then(|r| r.get("usage")))
            .or_else(|| val.get("result").and_then(|r| r.get("usageMetadata")))
            .or_else(|| val.get("stats").and_then(|s| s.get("usage")))
            .unwrap_or(&val);
        let raw_in = u64_field(
            usage_obj,
            &["input_tokens", "input", "inputTokens", "promptTokenCount"],
        );
        let raw_out = u64_field(
            usage_obj,
            &[
                "output_tokens",
                "output",
                "outputTokens",
                "candidatesTokenCount",
            ],
        );
        let raw_read = u64_field(
            usage_obj,
            &[
                "cache_read_tokens",
                "cached_input_tokens",
                "cacheRead",
                "cachedContentTokenCount",
            ],
        );
        let raw_write = u64_field(usage_obj, &["cache_write_tokens", "cacheWrite"]);
        if raw_in.is_some() || raw_out.is_some() || raw_read.is_some() || raw_write.is_some() {
            let cache_read = raw_read.unwrap_or(0);
            let cache_write = raw_write.unwrap_or(0);
            let mut input = raw_in.unwrap_or(0);
            if usage_obj.get("promptTokenCount").is_some() {
                input = input.saturating_sub(cache_read);
            }
            out.input_tokens = input;
            out.output_tokens = raw_out.unwrap_or(0);
            out.cache_read_tokens = cache_read;
            out.cache_write_tokens = cache_write;
        }
    }

    if saw_json {
        out.raw_text = if !delta_text.trim().is_empty() {
            delta_text
        } else {
            result_fallback.unwrap_or_default()
        };
    } else {
        out.raw_text = stdout.to_owned();
    }
    out
}

pub(crate) fn parse_prediction_stdout(
    harness: HarnessKind,
    stdout: &str,
) -> ParsedPredictionOutput {
    match harness {
        HarnessKind::Pi => parse_pi_prediction_output(stdout),
        HarnessKind::Codex => parse_codex_prediction_output(stdout),
        HarnessKind::Agy => parse_agy_prediction_output(stdout),
        HarnessKind::OpenCode
        | HarnessKind::QwenCode
        | HarnessKind::Kilo
        | HarnessKind::Omp
        | HarnessKind::Cline => ParsedPredictionOutput::default(),
    }
}

fn terminate_prediction_tree_bounded(tree: &mut ManagedProcessTree, timeout: Duration) {
    let _ = tree.job().terminate(1);
    let deadline = Instant::now() + timeout;
    loop {
        let _ = tree.try_wait();
        let empty = tree
            .alive_pids()
            .map(|pids| pids.is_empty())
            .unwrap_or(false);
        if empty || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_composer_prediction_worker(
    request_id: u64,
    thread_id: String,
    last_item_seq: i64,
    harness: HarnessKind,
    requested_model_id: Option<String>,
    prompt: String,
    codex_mode: CoreCodexMode,
    codex_catalog: Vec<CodexModelInfo>,
    pi_mode: CorePiMode,
    agy_mode: CoreAgyMode,
    cancel: Arc<AtomicBool>,
    async_tx: Sender<WorkerAsyncResult>,
) {
    let started_at = Instant::now();
    let emit_result = |completed: bool,
                       suggestion: Option<String>,
                       parsed: ParsedPredictionOutput| {
        let _ = async_tx.send_timeout(
            WorkerAsyncResult::ComposerPredictionFinished {
                request_id,
                thread_id: thread_id.clone(),
                last_item_seq,
                harness,
                requested_model_id: requested_model_id.clone(),
                reported_model_id: parsed.reported_model_id,
                reported_provider: parsed.reported_provider,
                suggestion,
                input_tokens: parsed.input_tokens,
                output_tokens: parsed.output_tokens,
                cache_read_tokens: parsed.cache_read_tokens,
                cache_write_tokens: parsed.cache_write_tokens,
                cost_micros_override: parsed.cost_micros_override,
                duration_ms: started_at.elapsed().as_millis() as u64,
                completed,
            },
            Duration::from_secs(2),
        );
    };

    if cancel.load(Ordering::Acquire) {
        emit_result(false, None, ParsedPredictionOutput::default());
        return;
    }

    let Ok(spec) = resolve_prediction_cli_spec(
        harness,
        requested_model_id.as_deref(),
        &prompt,
        &codex_mode,
        &codex_catalog,
        &pi_mode,
        &agy_mode,
    ) else {
        emit_result(false, None, ParsedPredictionOutput::default());
        return;
    };

    let mut cmd = build_prediction_command(&spec);
    let Ok(mut tree) = ManagedProcessTree::spawn(&mut cmd) else {
        emit_result(false, None, ParsedPredictionOutput::default());
        return;
    };

    let (stdin_pipe, stdout_pipe, stderr_pipe) = tree.take_stdio();
    if spec.prompt_via_stdin
        && let Some(mut stdin) = stdin_pipe
    {
        let prompt_bytes = prompt.into_bytes();
        let _ = thread::Builder::new()
            .name("composer-predict-stdin".to_string())
            .spawn(move || {
                let _ = stdin.write_all(&prompt_bytes);
                let _ = stdin.flush();
                drop(stdin);
            });
    }

    let (stdout_tx, stdout_rx) = mpsc::channel::<Option<String>>();
    let _ = thread::Builder::new()
        .name("composer-predict-stdout".to_string())
        .spawn(move || {
            let Some(pipe) = stdout_pipe else {
                let _ = stdout_tx.send(Some(String::new()));
                return;
            };
            let mut reader = BufReader::new(pipe.take((MAX_PREDICTION_STDOUT_BYTES + 1) as u64));
            let mut out = String::new();
            let mut total = 0usize;
            let mut raw_buf = Vec::new();
            loop {
                raw_buf.clear();
                match reader.read_until(b'\n', &mut raw_buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        total = total.saturating_add(n);
                        if n > MAX_PREDICTION_LINE_BYTES || total > MAX_PREDICTION_STDOUT_BYTES {
                            let _ = stdout_tx.send(None);
                            return;
                        }
                        out.push_str(&String::from_utf8_lossy(&raw_buf));
                    }
                    Err(_) => break,
                }
            }
            let _ = stdout_tx.send(Some(out));
        });

    if let Some(pipe) = stderr_pipe {
        let _ = thread::Builder::new()
            .name("composer-predict-stderr".to_string())
            .spawn(move || {
                let mut sink = Vec::new();
                let _ = pipe
                    .take(MAX_PREDICTION_STDERR_BYTES as u64)
                    .read_to_end(&mut sink);
            });
    }

    let deadline = started_at + PREDICTION_TIMEOUT;
    let mut cancelled = false;
    let mut timed_out = false;
    let mut exit_success = false;
    let mut stdout_collected: Option<String> = None;

    loop {
        if cancel.load(Ordering::Acquire) {
            cancelled = true;
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            break;
        }
        if stdout_collected.is_none()
            && let Ok(chunk) = stdout_rx.try_recv()
        {
            match chunk {
                Some(text) => stdout_collected = Some(text),
                None => {
                    timed_out = true;
                    break;
                }
            }
        }
        match tree.try_wait() {
            Ok(Some(status)) => {
                exit_success = status.success();
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }

    if !cancelled && !timed_out && stdout_collected.is_none() {
        let remain = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(500));
        if let Ok(Some(text)) = stdout_rx.recv_timeout(remain) {
            stdout_collected = Some(text);
        }
    }

    if tree.has_alive_processes() || cancelled || timed_out {
        terminate_prediction_tree_bounded(&mut tree, Duration::from_millis(400));
    }

    if cancelled || timed_out || !exit_success {
        emit_result(false, None, ParsedPredictionOutput::default());
        return;
    }

    let raw_stdout = stdout_collected.unwrap_or_default();
    let parsed = parse_prediction_stdout(harness, &raw_stdout);
    let suggestion =
        clean_prediction_suggestion(&parsed.raw_text, DEFAULT_PREDICTION_MAX_SUGGESTION_CHARS);
    emit_result(true, suggestion, parsed);
}

impl CoreWorker {
    #[cfg(test)]
    pub(super) fn prediction_request(
        &self,
        requested_by_user: bool,
        thread: &ThreadSummary,
        content: &str,
        user_item: &SequencedTranscriptItem,
    ) -> Option<PredictionRequest> {
        if !requested_by_user {
            return None;
        }
        let id = &thread.id;
        let meta = self.db.get_thread_creation_meta(id).ok()??;
        let lineage = self.db.get_thread_lineage(id).ok()??;
        let delegated = self.db.is_thread_delegated_child(id).ok()?;
        let busy = self.active_turns.contains_key(id)
            || self.active_pi_turns.contains_key(id)
            || self.active_agy_turns.contains_key(id)
            || self.pending_turn_launches.has_pending(id)
            || self.compacting_threads.contains(id)
            || self.pi_compacting_threads.contains(id)
            || thread.has_pending_interactions();
        if !eligible(requested_by_user, &meta, &lineage, delegated, busy, content) {
            return None;
        }
        PredictionRequest::new(user_item.item.id(), user_item.item_seq)
    }

    pub(super) fn cancel_prediction(&mut self, id: &str) {
        // Keep the filters: an old frame can still arrive after steer or opt-out.
        for prediction in [
            self.active_turns.get_mut(id).map(|t| &mut t.prediction),
            self.active_pi_turns.get_mut(id).map(|t| &mut t.prediction),
            self.active_agy_turns.get_mut(id).map(|t| &mut t.prediction),
        ]
        .into_iter()
        .flatten()
        {
            prediction.disable();
        }
        self.set_prediction_tail(id, false);
        self.handle_cancel_composer_prediction(Some(id.to_owned()));
        self.composer_predictor.cache.invalidate_thread(id);
    }

    pub(super) fn set_prediction_tail(&mut self, id: &str, pending: bool) {
        let changed = if pending {
            self.prediction_tails.insert(id.to_owned())
        } else {
            self.prediction_tails.remove(id)
        };
        if changed {
            self.emit(CoreEvent::PredictionTailPending {
                thread_id: id.to_owned(),
                pending,
            });
        }
    }

    pub(super) fn prediction_is_current(&self, id: &str, req: &PredictionRequest) -> bool {
        self.db
            .is_latest_user_message(id, &req.user_item_id, req.user_item_seq)
            .unwrap_or(false)
    }

    pub(super) fn publish_prediction(&self, thread_id: &str, prediction: TurnPrediction) {
        if let Some(req) = prediction.request
            && !prediction.candidates.is_empty()
            && self.prediction_is_current(thread_id, &req)
        {
            self.emit(CoreEvent::NextPromptsReady {
                thread_id: thread_id.to_owned(),
                user_item_id: req.user_item_id,
                user_item_seq: req.user_item_seq,
                candidates: prediction.candidates,
            });
        }
    }

    pub(super) fn prune_finished_prediction_workers(&mut self) {
        let mut still_running = Vec::new();
        for handle in std::mem::take(&mut self.composer_predictor.finished_workers) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                still_running.push(handle);
            }
        }
        self.composer_predictor.finished_workers = still_running;
    }

    fn is_pi_available_for_prediction(&self) -> bool {
        match &self.pi_mode {
            CorePiMode::Disabled => false,
            CorePiMode::AutoDiscover { override_path } => {
                discover_pi_binary(override_path.as_deref()).is_some()
            }
            CorePiMode::CustomLaunch(_) => true,
        }
    }

    fn resolve_prediction_target_harness(
        &self,
        requested: Option<HarnessKind>,
        thread_harness: HarnessKind,
    ) -> HarnessKind {
        if let Some(explicit) = requested {
            return explicit;
        }
        if self.is_pi_available_for_prediction() {
            HarnessKind::Pi
        } else {
            thread_harness
        }
    }

    pub(super) fn is_thread_eligible_for_composer_prediction(
        &self,
        thread: &ThreadSummary,
    ) -> bool {
        let id = &thread.id;
        let Ok(Some(meta)) = self.db.get_thread_creation_meta(id) else {
            return false;
        };
        let Ok(Some(lineage)) = self.db.get_thread_lineage(id) else {
            return false;
        };
        let Ok(delegated) = self.db.is_thread_delegated_child(id) else {
            return false;
        };
        let is_readonly_review = self
            .db
            .get_thread_capability_profile(id)
            .ok()
            .flatten()
            == Some(CapabilityProfile::ReadOnlyReview);
        let busy = thread.state.is_running()
            || self.active_turns.contains_key(id)
            || self.active_pi_turns.contains_key(id)
            || self.active_agy_turns.contains_key(id)
            || self.pending_turn_launches.has_pending(id)
            || self.compacting_threads.contains(id)
            || self.pi_compacting_threads.contains(id)
            || thread.has_pending_interactions();
        sideband_prediction_eligible(&meta, &lineage, delegated, busy, is_readonly_review)
    }

    pub(super) fn handle_request_composer_prediction(
        &mut self,
        thread_id: String,
        requested_harness: Option<HarnessKind>,
        requested_model_id: Option<String>,
        now_ms: i64,
    ) {
        self.prune_finished_prediction_workers();

        let Ok(Some(thread)) = self.db.get_thread_metadata(&thread_id, now_ms) else {
            return;
        };
        if !self.is_thread_eligible_for_composer_prediction(&thread) {
            return;
        }
        let Ok(tail_page) = self
            .db
            .load_transcript_tail(&thread_id, PREDICTION_TRANSCRIPT_FETCH_LIMIT)
        else {
            return;
        };
        let Some(last_item_seq) = tail_page.latest_seq else {
            return;
        };
        let has_assistant_turn = tail_page
            .items
            .iter()
            .any(|entry| matches!(entry.item, TranscriptItem::AssistantMessage { .. }));
        if !has_assistant_turn {
            return;
        }

        let target_harness =
            self.resolve_prediction_target_harness(requested_harness, thread.harness);
        let normalized_model = requested_model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cache_key = PredictionCacheKey::new(
            &thread_id,
            last_item_seq,
            target_harness,
            normalized_model.as_deref(),
        );

        if let Some(cached_suggestion) = self.composer_predictor.cache.get(&cache_key, now_ms) {
            if let Some(prev) = self.composer_predictor.active_by_thread.remove(&thread_id) {
                prev.cancel.store(true, Ordering::Release);
                self.composer_predictor.finished_workers.push(prev.handle);
            }
            self.emit(CoreEvent::ComposerPredictionPending {
                thread_id: thread_id.clone(),
                last_item_seq,
                pending: false,
            });
            self.emit(CoreEvent::ComposerPredictionReady {
                thread_id,
                last_item_seq,
                suggestion: cached_suggestion,
                harness: target_harness,
                model_id: normalized_model,
                cached: true,
            });
            return;
        }

        // Deduplicate identical in-flight prediction requests for the same round & route.
        if let Some(existing) = self.composer_predictor.active_by_thread.get(&thread_id)
            && existing.last_item_seq == last_item_seq
            && existing.harness == target_harness
            && existing.model_id == normalized_model
        {
            return;
        }

        let cwd = self.db.get_thread_working_dir(&thread_id).ok().flatten();
        let items: Vec<TranscriptItem> = tail_page.items.into_iter().map(|e| e.item).collect();
        let transcript = build_prediction_transcript(
            &items,
            cwd.as_deref(),
            DEFAULT_PREDICTION_MAX_CONTEXT_MESSAGES,
            DEFAULT_PREDICTION_MAX_MESSAGE_CHARS,
        );
        if transcript.is_empty() {
            return;
        }

        let system = build_prediction_system_prompt(DEFAULT_PREDICTION_MAX_SUGGESTION_CHARS);
        let prompt = format!("[SYSTEM]\n{system}\n\n{transcript}");

        // Cancel any superseded prediction on this thread before launching the new one.
        if let Some(prev) = self.composer_predictor.active_by_thread.remove(&thread_id) {
            prev.cancel.store(true, Ordering::Release);
            self.composer_predictor.finished_workers.push(prev.handle);
        }

        self.composer_predictor.next_request_id =
            self.composer_predictor.next_request_id.wrapping_add(1).max(1);
        let request_id = self.composer_predictor.next_request_id;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let async_tx = self.async_result_tx.clone();
        let codex_mode = self.codex_mode.clone();
        let codex_catalog = self.codex_catalog.clone();
        let pi_mode = self.pi_mode.clone();
        let agy_mode = self.agy_quota_mode.clone();
        let tid_bg = thread_id.clone();
        let model_bg = normalized_model.clone();

        match thread::Builder::new()
            .name(format!("composer-predict-{}", target_harness.code()))
            .spawn(move || {
                run_composer_prediction_worker(
                    request_id,
                    tid_bg,
                    last_item_seq,
                    target_harness,
                    model_bg,
                    prompt,
                    codex_mode,
                    codex_catalog,
                    pi_mode,
                    agy_mode,
                    cancel_bg,
                    async_tx,
                );
            }) {
            Ok(handle) => {
                self.composer_predictor.active_by_thread.insert(
                    thread_id.clone(),
                    ActiveComposerPredictionTask {
                        request_id,
                        last_item_seq,
                        harness: target_harness,
                        model_id: normalized_model,
                        cancel,
                        handle,
                    },
                );
                self.emit(CoreEvent::ComposerPredictionPending {
                    thread_id,
                    last_item_seq,
                    pending: true,
                });
            }
            Err(_) => {
                self.emit(CoreEvent::ComposerPredictionPending {
                    thread_id,
                    last_item_seq,
                    pending: false,
                });
            }
        }
    }

    pub(super) fn handle_cancel_composer_prediction(&mut self, thread_id: Option<String>) {
        self.prune_finished_prediction_workers();
        match thread_id {
            Some(tid) => {
                if let Some(task) = self.composer_predictor.active_by_thread.remove(&tid) {
                    task.cancel.store(true, Ordering::Release);
                    let seq = task.last_item_seq;
                    self.composer_predictor.finished_workers.push(task.handle);
                    self.emit(CoreEvent::ComposerPredictionPending {
                        thread_id: tid,
                        last_item_seq: seq,
                        pending: false,
                    });
                }
            }
            None => {
                let drained: Vec<_> = self
                    .composer_predictor
                    .active_by_thread
                    .drain()
                    .collect();
                for (tid, task) in drained {
                    task.cancel.store(true, Ordering::Release);
                    let seq = task.last_item_seq;
                    self.composer_predictor.finished_workers.push(task.handle);
                    self.emit(CoreEvent::ComposerPredictionPending {
                        thread_id: tid,
                        last_item_seq: seq,
                        pending: false,
                    });
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_composer_prediction_finished(
        &mut self,
        request_id: u64,
        thread_id: String,
        last_item_seq: i64,
        harness: HarnessKind,
        requested_model_id: Option<String>,
        reported_model_id: Option<String>,
        reported_provider: Option<String>,
        suggestion: Option<String>,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cost_micros_override: Option<u64>,
        duration_ms: u64,
        completed: bool,
        now_ms: i64,
    ) {
        // Persist honest token/cost accounting for every completed prediction call (hit or empty)
        // in the isolated `composer_prediction_usage` table, never touching main-session stats.
        if completed {
            let effective_model = reported_model_id
                .clone()
                .or_else(|| requested_model_id.clone())
                .unwrap_or_default();
            let usage_record = ComposerPredictionUsageRecord {
                timestamp_ms: now_ms,
                thread_id: thread_id.clone(),
                harness,
                model_id: effective_model,
                provider: reported_provider,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                duration_ms,
                produced_suggestion: suggestion.is_some(),
                cost_micros_override,
            };
            let _ = record_composer_prediction_usage(
                self.db.conn(),
                &usage_record,
                &self.price_catalog,
            );
        }

        let is_current_task = self
            .composer_predictor
            .active_by_thread
            .get(&thread_id)
            .is_some_and(|t| t.request_id == request_id);
        if !is_current_task {
            // Cancelled or superseded by a newer request; never publish stale results.
            return;
        }
        if let Some(task) = self.composer_predictor.active_by_thread.remove(&thread_id) {
            if task.handle.is_finished() {
                let _ = task.handle.join();
            } else {
                self.composer_predictor.finished_workers.push(task.handle);
            }
        }

        self.emit(CoreEvent::ComposerPredictionPending {
            thread_id: thread_id.clone(),
            last_item_seq,
            pending: false,
        });

        if !completed {
            return;
        }

        // Verify the thread has not advanced to a newer item or become busy while in flight.
        let latest_seq = self
            .db
            .load_transcript_tail(&thread_id, 1)
            .ok()
            .and_then(|page| page.latest_seq);
        let thread_still_idle = self
            .db
            .get_thread_metadata(&thread_id, now_ms)
            .ok()
            .flatten()
            .is_some_and(|t| self.is_thread_eligible_for_composer_prediction(&t));
        if latest_seq != Some(last_item_seq) || !thread_still_idle {
            return;
        }

        let cache_key = PredictionCacheKey::new(
            &thread_id,
            last_item_seq,
            harness,
            requested_model_id.as_deref(),
        );
        self.composer_predictor
            .cache
            .put(cache_key, suggestion.clone(), now_ms);

        self.emit(CoreEvent::ComposerPredictionReady {
            thread_id,
            last_item_seq,
            suggestion,
            harness,
            model_id: reported_model_id.or(requested_model_id),
            cached: false,
        });
    }

    pub(super) fn shutdown_composer_predictions(&mut self) {
        for (_, task) in self.composer_predictor.active_by_thread.drain() {
            task.cancel.store(true, Ordering::Release);
            let _ = task.handle.join();
        }
        for handle in std::mem::take(&mut self.composer_predictor.finished_workers) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_frame_cannot_create_a_streaming_row() {
        let mut turn = TurnPrediction::default();
        assert!(turn.push("a", "  \n\n").0.is_empty());
        assert!(
            turn.push("a", "⟦SB1:17d4f30ac8ab0123⟧[]⟦/SB1⟧")
                .0
                .is_empty()
        );
        assert!(turn.complete("a", None, true).trim().is_empty());
    }

    #[test]
    fn full_message_wins_and_following_tool_invalidates_candidates() {
        let request = PredictionRequest::new("u", 3).unwrap();
        let frame = format!("答复\n⟦SB1:{}⟧[\"再看日志\"]⟦/SB1⟧", request.nonce);
        let mut turn = TurnPrediction::new(Some(request));
        turn.start("comment", false);
        assert_eq!(turn.push("comment", &frame), ("答复".into(), true));
        assert_eq!(turn.complete("comment", None, false), "答复");
        assert!(turn.candidates.is_empty());
        turn.replace("a", &frame);
        assert_eq!(turn.complete("a", Some("修正后"), true), "修正后");
        assert!(turn.candidates.is_empty());
        turn.start("b", true);
        assert_eq!(turn.complete("b", Some(&frame), true), "答复");
        assert_eq!(turn.candidates, ["再看日志"]);
        turn.invalidate();
        assert!(turn.candidates.is_empty());
    }
}
