//! Secret pattern scanning and host control token hard-blocking (`WO-160`).
//!
//! Enforces the Phase-1 honest security boundary:
//! - Host session control tokens (`P4D_SESSION_TOKEN`, `SB_SESSION_TOKEN`,
//!   `WORKBENCH_SESSION_TOKEN`, plus any live in-memory bearer tokens) are **hard-blocked**
//!   across every managed surface AND Composer paste with zero bypass.
//! - Suspected third-party plaintext credentials (API keys, GitHub PATs, AWS keys, PEM private
//!   keys, Bearer JWTs, Slack tokens) are rejected on all host-managed context surfaces and
//!   surfaced as a 3-action guard in the Composer.

use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde::{Deserialize, Serialize};

use crate::control::pipe::{
    ENV_P4D_SESSION_TOKEN, ENV_SB_SESSION_TOKEN, ENV_WORKBENCH_SESSION_TOKEN,
};

/// One matched byte span for a live in-memory host session token (`WO-160` P1-11).
/// Carries only byte offsets and a redacted preview — raw token strings NEVER leave the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveHostTokenMatch {
    pub byte_start: usize,
    pub byte_end: usize,
    pub preview_redacted: String,
}

/// Process-local matcher closure registered by an active `SessionCredentialRegistry` (`P1-11`).
pub type LiveHostTokenMatcher = dyn Fn(&str) -> Vec<LiveHostTokenMatch> + Send + Sync;

static LIVE_HOST_TOKEN_MATCHERS: OnceLock<Mutex<Vec<Weak<LiveHostTokenMatcher>>>> =
    OnceLock::new();

/// Registers a weak live-token matcher owned by an active `SessionCredentialRegistry` (`P1-11`).
/// Automatically pruned once all clones of the owning registry drop; never exports raw tokens.
pub(crate) fn register_live_host_token_matcher(matcher: Weak<LiveHostTokenMatcher>) {
    let list = LIVE_HOST_TOKEN_MATCHERS.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = list.lock().unwrap_or_else(|p| p.into_inner());
    guard.retain(|w| w.strong_count() > 0);
    guard.push(matcher);
}

fn collect_registered_live_host_token_matches(text: &str) -> Vec<LiveHostTokenMatch> {
    if text.len() < 16 {
        return Vec::new();
    }
    let Some(list) = LIVE_HOST_TOKEN_MATCHERS.get() else {
        return Vec::new();
    };
    let strongs: Vec<Arc<LiveHostTokenMatcher>> = {
        let mut guard = list.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::with_capacity(guard.len());
        guard.retain(|w| {
            if let Some(arc) = w.upgrade() {
                out.push(arc);
                true
            } else {
                false
            }
        });
        out
    };
    let mut matches = Vec::new();
    for matcher in strongs {
        matches.extend(matcher(text));
    }
    matches
}

/// Severity/category of a detected secret pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    /// Pocket4D local control-plane bearer token (`P4D_SESSION_TOKEN` / legacy aliases).
    /// Always hard-blocked with no "paste verbatim" bypass.
    HostSessionControlToken,
    /// Suspected third-party plaintext credential (API key, PAT, private key, JWT, etc.).
    ThirdPartyCredential,
}

/// Host-managed surface being validated before persistence, emission, or paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretSurface {
    PinnedFact,
    ProjectConventions,
    CredentialGuide,
    DelegationBrief,
    ScheduledTask,
    FrozenPrefix,
    PiSidecar,
    HandoffPreview,
    DiagnosticLog,
    ComposerPaste,
}

impl SecretSurface {
    pub const fn label(self) -> &'static str {
        match self {
            Self::PinnedFact => "必留事实",
            Self::ProjectConventions => "项目约定",
            Self::CredentialGuide => "凭证用途指引",
            Self::DelegationBrief => "任务简报 Brief",
            Self::ScheduledTask => "定时任务",
            Self::FrozenPrefix => "静态冻结前缀",
            Self::PiSidecar => "Pi 上下文 Sidecar",
            Self::HandoffPreview => "跨引擎交接预览",
            Self::DiagnosticLog => "诊断日志",
            Self::ComposerPaste => "输入框粘贴",
        }
    }
}

/// One detected secret finding with redacted preview (never echoes full plaintext).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretFinding {
    pub kind: SecretKind,
    pub rule_id: String,
    pub label: String,
    pub preview_redacted: String,
}

/// Aggregated scan result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretScanResult {
    pub findings: Vec<SecretFinding>,
}

impl SecretScanResult {
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn has_host_session_token(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.kind == SecretKind::HostSessionControlToken)
    }

    pub fn has_third_party_credential(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.kind == SecretKind::ThirdPartyCredential)
    }

    pub fn summary_labels(&self) -> Vec<String> {
        let mut labels = Vec::new();
        for f in &self.findings {
            if !labels.contains(&f.label) {
                labels.push(f.label.clone());
            }
        }
        labels
    }
}

/// Structured rejection error when a managed surface blocks suspected secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretBlockError {
    pub surface: SecretSurface,
    pub scan: SecretScanResult,
}

impl SecretBlockError {
    pub fn is_host_token_block(&self) -> bool {
        self.scan.has_host_session_token()
    }
}

impl fmt::Display for SecretBlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let labels = self.scan.summary_labels().join("、");
        if self.is_host_token_block() {
            write!(
                f,
                "已硬阻断写入「{}」：检测到 Pocket4D 控制面会话令牌（{}），严禁持久化或传播控制面凭据",
                self.surface.label(),
                labels
            )
        } else {
            write!(
                f,
                "已拦截写入「{}」：检测到疑似明文密钥（{}），请改用凭证用途别名或移除明文",
                self.surface.label(),
                labels
            )
        }
    }
}

impl std::error::Error for SecretBlockError {}

/// Decision returned for Composer clipboard paste inspection (`T-15b`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposerPasteDecision {
    /// Clean text — paste immediately.
    AllowClean,
    /// Third-party credential suspected — show 3-action guard
    /// (Cancel / Insert credential alias hint / Paste verbatim).
    WarnThirdParty(SecretScanResult),
    /// Host session control token detected — hard block with NO verbatim bypass.
    HardBlockHostToken(SecretScanResult),
}

/// Configurable scanner holding optional live active bearer tokens for exact matching.
#[derive(Debug, Clone, Default)]
pub struct SecretPatternScanner {
    live_host_tokens: Vec<String>,
}

impl SecretPatternScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_live_host_tokens<I, S>(tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let live_host_tokens = tokens
            .into_iter()
            .map(Into::into)
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() >= 16)
            .collect();
        Self { live_host_tokens }
    }

    pub fn scan(&self, text: &str) -> SecretScanResult {
        let refs: Vec<&str> = self.live_host_tokens.iter().map(String::as_str).collect();
        scan_for_suspected_secrets_with_live_tokens(text, &refs)
    }

    pub fn ensure_clean(&self, text: &str, surface: SecretSurface) -> Result<(), SecretBlockError> {
        let refs: Vec<&str> = self.live_host_tokens.iter().map(String::as_str).collect();
        ensure_no_managed_secret_with_live_tokens(text, surface, &refs)
    }
}

const HOST_TOKEN_ENV_NAMES: &[&str] = &[
    ENV_P4D_SESSION_TOKEN,
    ENV_SB_SESSION_TOKEN,
    ENV_WORKBENCH_SESSION_TOKEN,
];

fn redact_token(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

pub(crate) fn redact_secret_preview(raw: &str) -> String {
    redact_token(raw)
}

fn push_unique_finding(findings: &mut Vec<SecretFinding>, finding: SecretFinding) {
    if !findings
        .iter()
        .any(|f| f.kind == finding.kind && f.rule_id == finding.rule_id && f.preview_redacted == finding.preview_redacted)
    {
        findings.push(finding);
    }
}

/// Scans `text` for suspected secrets using built-in rules plus current process host token env vars.
pub fn scan_for_suspected_secrets(text: &str) -> SecretScanResult {
    scan_for_suspected_secrets_with_live_tokens(text, &[])
}

/// Scans `text` for suspected secrets, also matching any caller-supplied live active host
/// session bearer tokens verbatim (hard-blocked as `SecretKind::HostSessionControlToken`).
pub fn scan_for_suspected_secrets_with_live_tokens(
    text: &str,
    live_tokens: &[&str],
) -> SecretScanResult {
    let mut findings = Vec::new();
    if text.is_empty() {
        return SecretScanResult { findings };
    }

    // 1. Live active in-memory session tokens (caller-supplied + registered credential registries, P1-11).
    for &tok in live_tokens {
        let trimmed = tok.trim();
        if trimmed.len() >= 16 && text.contains(trimmed) {
            push_unique_finding(
                &mut findings,
                SecretFinding {
                    kind: SecretKind::HostSessionControlToken,
                    rule_id: "host_live_session_token".to_string(),
                    label: "P4D_SESSION_TOKEN（活跃令牌）".to_string(),
                    preview_redacted: redact_token(trimmed),
                },
            );
        }
    }
    for m in collect_registered_live_host_token_matches(text) {
        push_unique_finding(
            &mut findings,
            SecretFinding {
                kind: SecretKind::HostSessionControlToken,
                rule_id: "host_live_session_token".to_string(),
                label: "P4D_SESSION_TOKEN（活跃令牌）".to_string(),
                preview_redacted: m.preview_redacted,
            },
        );
    }

    // 2. Process-inherited host control token env values (exact substring match when set).
    for &env_name in HOST_TOKEN_ENV_NAMES {
        if let Ok(val) = std::env::var(env_name) {
            let trimmed = val.trim();
            if trimmed.len() >= 16 && text.contains(trimmed) {
                push_unique_finding(
                    &mut findings,
                    SecretFinding {
                        kind: SecretKind::HostSessionControlToken,
                        rule_id: "host_env_session_token_value".to_string(),
                        label: format!("{env_name}（当前会话令牌）"),
                        preview_redacted: redact_token(trimmed),
                    },
                );
            }
        }
    }

    // 3. Literal assignments / exports / JSON fields carrying P4D_SESSION_TOKEN / SB_SESSION_TOKEN
    //    / WORKBENCH_SESSION_TOKEN with a concrete secret-looking value.
    detect_host_token_assignments(text, &mut findings);

    // 4. PEM private key blocks.
    detect_pem_private_key(text, &mut findings);

    // 5. Bearer JWTs and long Authorization: Bearer tokens.
    detect_bearer_tokens(text, &mut findings);

    // 6. Tokenized credential prefixes (`sk-`, `sk-ant-`, `sk-proj-`, `ghp_`, `gho_`, `github_pat_`,
    //    `AKIA`, `ASIA`, `AIza`, `xox[baprs]-`).
    detect_prefixed_credentials(text, &mut findings);

    SecretScanResult { findings }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

fn is_placeholder_value(val: &str) -> bool {
    let lower = val.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    matches!(
        lower.as_str(),
        "redacted"
            | "<redacted>"
            | "your_token"
            | "<token>"
            | "placeholder"
            | "null"
            | "none"
            | "true"
            | "false"
            | "xxx"
            | "***"
    ) || lower.starts_with('$')
        || lower.starts_with("<")
        || lower.starts_with("${")
        || lower.starts_with("env:")
}

fn detect_host_token_assignments(text: &str, findings: &mut Vec<SecretFinding>) {
    let upper = text.to_ascii_uppercase();
    for &env_name in HOST_TOKEN_ENV_NAMES {
        let mut offset = 0usize;
        while let Some(rel) = upper[offset..].find(env_name) {
            let abs = offset + rel;
            let after_key = abs + env_name.len();
            offset = after_key;

            // Inspect following separator (`=`, `:`, whitespace, quotes) and candidate value.
            let rest = &text[after_key..];
            let mut idx = 0usize;
            let bytes = rest.as_bytes();
            let mut saw_delim = false;
            while idx < bytes.len() && idx < 16 {
                match bytes[idx] {
                    b'=' | b':' => {
                        saw_delim = true;
                        idx += 1;
                    }
                    b' ' | b'\t' | b'"' | b'\'' => {
                        idx += 1;
                    }
                    _ => break,
                }
            }
            if !saw_delim || idx >= bytes.len() {
                continue;
            }
            let val_start = idx;
            while idx < bytes.len() && is_token_char(bytes[idx]) {
                idx += 1;
            }
            let candidate = &rest[val_start..idx];
            // Require >= 16 chars (real tokens are 64 hex chars) and not a placeholder/var ref.
            if candidate.len() >= 16 && !is_placeholder_value(candidate) {
                push_unique_finding(
                    findings,
                    SecretFinding {
                        kind: SecretKind::HostSessionControlToken,
                        rule_id: "host_session_token_assignment".to_string(),
                        label: format!("{env_name} 控制面令牌"),
                        preview_redacted: redact_token(candidate),
                    },
                );
            }
        }
    }
}

fn detect_pem_private_key(text: &str, findings: &mut Vec<SecretFinding>) {
    let upper = text.to_ascii_uppercase();
    for marker in [
        "-----BEGIN PRIVATE KEY-----",
        "-----BEGIN RSA PRIVATE KEY-----",
        "-----BEGIN EC PRIVATE KEY-----",
        "-----BEGIN OPENSSH PRIVATE KEY-----",
        "-----BEGIN DSA PRIVATE KEY-----",
        "-----BEGIN ENCRYPTED PRIVATE KEY-----",
        "-----BEGIN PGP PRIVATE KEY BLOCK-----",
    ] {
        if upper.contains(marker) {
            push_unique_finding(
                findings,
                SecretFinding {
                    kind: SecretKind::ThirdPartyCredential,
                    rule_id: "pem_private_key".to_string(),
                    label: "PEM 私钥".to_string(),
                    preview_redacted: "-----BEGIN … PRIVATE KEY-----".to_string(),
                },
            );
            break;
        }
    }
}

fn detect_bearer_tokens(text: &str, findings: &mut Vec<SecretFinding>) {
    let lower = text.to_ascii_lowercase();
    let needle = "bearer ";
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find(needle) {
        let abs = offset + rel + needle.len();
        offset = abs;
        let rest = &text[abs..];
        let trimmed = rest.trim_start_matches([' ', '\t']);
        let bytes = trimmed.as_bytes();
        let mut end = 0usize;
        while end < bytes.len() && is_token_char(bytes[end]) {
            end += 1;
        }
        let tok = &trimmed[..end];
        if tok.is_empty() || is_placeholder_value(tok) {
            continue;
        }
        // JWT (`eyJ... . ... . ...`)
        let dot_parts: Vec<&str> = tok.split('.').collect();
        if tok.starts_with("eyJ")
            && dot_parts.len() == 3
            && dot_parts.iter().all(|p| p.len() >= 6)
        {
            push_unique_finding(
                findings,
                SecretFinding {
                    kind: SecretKind::ThirdPartyCredential,
                    rule_id: "bearer_jwt".to_string(),
                    label: "Bearer JWT 令牌".to_string(),
                    preview_redacted: redact_token(tok),
                },
            );
            continue;
        }
        if tok.len() >= 24 && tok.bytes().any(|b| b.is_ascii_digit()) {
            push_unique_finding(
                findings,
                SecretFinding {
                    kind: SecretKind::ThirdPartyCredential,
                    rule_id: "bearer_token".to_string(),
                    label: "Bearer 认证令牌".to_string(),
                    preview_redacted: redact_token(tok),
                },
            );
        }
    }
}

fn detect_prefixed_credentials(text: &str, findings: &mut Vec<SecretFinding>) {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_token_char(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_token_char(bytes[i]) {
            i += 1;
        }
        let tok = &text[start..i];
        if tok.len() < 16 {
            continue;
        }

        if let Some((rule_id, label)) = match_credential_token(tok) {
            push_unique_finding(
                findings,
                SecretFinding {
                    kind: SecretKind::ThirdPartyCredential,
                    rule_id: rule_id.to_string(),
                    label: label.to_string(),
                    preview_redacted: redact_token(tok),
                },
            );
        }
    }
}

fn match_credential_token(tok: &str) -> Option<(&'static str, &'static str)> {
    // Anthropic API key
    if let Some(rest) = tok.strip_prefix("sk-ant-")
        && rest.len() >= 16
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(("anthropic_api_key", "Anthropic API 密钥 (sk-ant-)"));
    }
    // OpenAI project key
    if let Some(rest) = tok.strip_prefix("sk-proj-")
        && rest.len() >= 16
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(("openai_proj_key", "OpenAI API 密钥 (sk-proj-)"));
    }
    // Generic OpenAI-style secret key (`sk-...`)
    if let Some(rest) = tok.strip_prefix("sk-")
        && rest.len() >= 20
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(("openai_api_key", "API 密钥 (sk-)"));
    }
    // GitHub fine-grained PAT
    if let Some(rest) = tok.strip_prefix("github_pat_")
        && rest.len() >= 20
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Some(("github_fine_pat", "GitHub PAT (github_pat_)"));
    }
    // GitHub classic / OAuth / server tokens
    for (prefix, rule_id, label) in [
        ("ghp_", "github_pat", "GitHub PAT (ghp_)"),
        ("gho_", "github_oauth", "GitHub OAuth 令牌 (gho_)"),
        ("ghu_", "github_user_token", "GitHub 用户令牌 (ghu_)"),
        ("ghs_", "github_server_token", "GitHub 服务端令牌 (ghs_)"),
    ] {
        if let Some(rest) = tok.strip_prefix(prefix)
            && rest.len() >= 20
            && rest.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Some((rule_id, label));
        }
    }
    // AWS access key ID (`AKIA` / `ASIA` + 16 uppercase alnum)
    if (tok.starts_with("AKIA") || tok.starts_with("ASIA"))
        && tok.len() == 20
        && tok[4..].bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Some(("aws_access_key_id", "AWS Access Key (AKIA/ASIA)"));
    }
    // Google API key (`AIza` + >= 20 chars)
    if let Some(rest) = tok.strip_prefix("AIza")
        && rest.len() >= 20
        && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Some(("google_api_key", "Google API 密钥 (AIza)"));
    }
    // Slack tokens
    if (tok.starts_with("xoxb-")
        || tok.starts_with("xoxp-")
        || tok.starts_with("xoxa-")
        || tok.starts_with("xoxr-")
        || tok.starts_with("xoxs-"))
        && tok.len() >= 21
    {
        return Some(("slack_token", "Slack 令牌 (xox-)"));
    }
    // Raw standalone JWT (`eyJ... . ... . ...`)
    if tok.starts_with("eyJ") {
        let parts: Vec<&str> = tok.split('.').collect();
        if parts.len() == 3 && parts.iter().all(|p| p.len() >= 10) {
            return Some(("jwt_token", "JWT 令牌"));
        }
    }
    None
}

/// Validates that `text` contains no suspected secrets (third-party or host control tokens).
pub fn ensure_no_managed_secret(
    text: &str,
    surface: SecretSurface,
) -> Result<(), SecretBlockError> {
    ensure_no_managed_secret_with_live_tokens(text, surface, &[])
}

/// Validates that `text` contains no suspected secrets or live active host control tokens.
pub fn ensure_no_managed_secret_with_live_tokens(
    text: &str,
    surface: SecretSurface,
    live_tokens: &[&str],
) -> Result<(), SecretBlockError> {
    let scan = scan_for_suspected_secrets_with_live_tokens(text, live_tokens);
    if scan.is_clean() {
        Ok(())
    } else {
        Err(SecretBlockError { surface, scan })
    }
}

/// Validates specifically that `text` contains no Pocket4D host session control token
/// (`P4D_SESSION_TOKEN`, `SB_SESSION_TOKEN`, `WORKBENCH_SESSION_TOKEN`, or live tokens).
pub fn ensure_no_host_session_token(
    text: &str,
    surface: SecretSurface,
    live_tokens: &[&str],
) -> Result<(), SecretBlockError> {
    let mut scan = scan_for_suspected_secrets_with_live_tokens(text, live_tokens);
    scan.findings
        .retain(|f| f.kind == SecretKind::HostSessionControlToken);
    if scan.is_clean() {
        Ok(())
    } else {
        Err(SecretBlockError { surface, scan })
    }
}

/// Classifies text pasted into the Composer before draft persistence or FTS5 indexing (`T-15b`).
///
/// - Host session control tokens (`P4D_SESSION_TOKEN` etc.) return `HardBlockHostToken` (no bypass).
/// - Third-party credentials return `WarnThirdParty` (3 actions: Cancel / Replace with alias / Paste verbatim).
/// - Clean text returns `AllowClean`.
pub fn classify_composer_paste(text: &str, live_tokens: &[&str]) -> ComposerPasteDecision {
    let scan = scan_for_suspected_secrets_with_live_tokens(text, live_tokens);
    if scan.has_host_session_token() {
        ComposerPasteDecision::HardBlockHostToken(scan)
    } else if scan.has_third_party_credential() {
        ComposerPasteDecision::WarnThirdParty(scan)
    } else {
        ComposerPasteDecision::AllowClean
    }
}

/// Sanitizes diagnostic logs / persisted notices via `SecretSurface::DiagnosticLog` (`WO-160`, P1-5):
/// returns `text` untouched on the clean fast path, and replaces any suspected secret or host
/// session token span with `[REDACTED:<rule_id>]` (safe inside both plain text and JSON strings).
pub fn sanitize_diagnostic_log_text(text: &str) -> String {
    let env_tokens: Vec<String> = HOST_TOKEN_ENV_NAMES
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|v| !v.trim().is_empty())
        .collect();
    let token_refs: Vec<&str> = env_tokens.iter().map(String::as_str).collect();
    if ensure_no_managed_secret_with_live_tokens(text, SecretSurface::DiagnosticLog, &token_refs)
        .is_ok()
    {
        return text.to_string();
    }

    let mut spans: Vec<(usize, usize, &'static str)> = Vec::new();

    // 1. Live/env & registry-issued host session control tokens (`P1-11`).
    for &tok in &token_refs {
        let trimmed = tok.trim();
        if trimmed.len() >= 16 {
            for (start, _) in text.match_indices(trimmed) {
                spans.push((start, start + trimmed.len(), "host_env_session_token_value"));
            }
        }
    }
    for m in collect_registered_live_host_token_matches(text) {
        spans.push((m.byte_start, m.byte_end, "host_live_session_token"));
    }

    // 2. Literal host token assignments (`P4D_SESSION_TOKEN=<val>`).
    let upper = text.to_ascii_uppercase();
    for &env_name in HOST_TOKEN_ENV_NAMES {
        let mut offset = 0usize;
        while let Some(rel) = upper[offset..].find(env_name) {
            let after_key = offset + rel + env_name.len();
            offset = after_key;
            let rest = &text[after_key..];
            let bytes = rest.as_bytes();
            let mut idx = 0usize;
            let mut saw_delim = false;
            while idx < bytes.len() && idx < 16 {
                match bytes[idx] {
                    b'=' | b':' => {
                        saw_delim = true;
                        idx += 1;
                    }
                    b' ' | b'\t' | b'"' | b'\'' => idx += 1,
                    _ => break,
                }
            }
            if !saw_delim || idx >= bytes.len() {
                continue;
            }
            let val_start = idx;
            while idx < bytes.len() && is_token_char(bytes[idx]) {
                idx += 1;
            }
            let candidate = &rest[val_start..idx];
            if candidate.len() >= 16 && !is_placeholder_value(candidate) {
                spans.push((
                    after_key + val_start,
                    after_key + idx,
                    "host_session_token_assignment",
                ));
            }
        }
    }

    // 3. Full PEM private key blocks (`WO-160` P1-12): redacts the ENTIRE block including
    //    multiline Base64 bodies, JSON-escaped `\n` blocks, and unclosed/truncated blocks
    //    (stopping before an unescaped `"` when embedded in JSON so JSON stays valid).
    const PEM_BLOCK_PAIRS: &[(&str, &str)] = &[
        ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----"),
        ("-----BEGIN RSA PRIVATE KEY-----", "-----END RSA PRIVATE KEY-----"),
        ("-----BEGIN EC PRIVATE KEY-----", "-----END EC PRIVATE KEY-----"),
        ("-----BEGIN OPENSSH PRIVATE KEY-----", "-----END OPENSSH PRIVATE KEY-----"),
        ("-----BEGIN DSA PRIVATE KEY-----", "-----END DSA PRIVATE KEY-----"),
        ("-----BEGIN ENCRYPTED PRIVATE KEY-----", "-----END ENCRYPTED PRIVATE KEY-----"),
        ("-----BEGIN PGP PRIVATE KEY BLOCK-----", "-----END PGP PRIVATE KEY BLOCK-----"),
    ];
    for &(begin_marker, end_marker) in PEM_BLOCK_PAIRS {
        let mut offset = 0usize;
        while let Some(rel) = upper[offset..].find(begin_marker) {
            let start = offset + rel;
            let after_begin = start + begin_marker.len();
            let end = if let Some(end_rel) = upper[after_begin..].find(end_marker) {
                after_begin + end_rel + end_marker.len()
            } else if let Some(generic_end_rel) = upper[after_begin..].find("-----END ")
                && let Some(close_dashes) =
                    upper[after_begin + generic_end_rel + 9..].find("-----")
            {
                after_begin + generic_end_rel + 9 + close_dashes + 5
            } else {
                find_unescaped_quote(text, after_begin).unwrap_or(text.len())
            };
            spans.push((start, end, "pem_private_key"));
            offset = end;
        }
    }

    // 4. Bearer JWT / long Bearer tokens.
    let lower = text.to_ascii_lowercase();
    let needle = "bearer ";
    let mut b_offset = 0usize;
    while let Some(rel) = lower[b_offset..].find(needle) {
        let abs = b_offset + rel + needle.len();
        b_offset = abs;
        let rest = &text[abs..];
        let leading = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        let trimmed = &rest[leading..];
        let bytes = trimmed.as_bytes();
        let mut end = 0usize;
        while end < bytes.len() && is_token_char(bytes[end]) {
            end += 1;
        }
        let tok = &trimmed[..end];
        if tok.is_empty() || is_placeholder_value(tok) {
            continue;
        }
        let dot_parts: Vec<&str> = tok.split('.').collect();
        if tok.starts_with("eyJ")
            && dot_parts.len() == 3
            && dot_parts.iter().all(|p| p.len() >= 6)
        {
            spans.push((abs + leading, abs + leading + end, "bearer_jwt"));
        } else if tok.len() >= 24 && tok.bytes().any(|b| b.is_ascii_digit()) {
            spans.push((abs + leading, abs + leading + end, "bearer_token"));
        }
    }

    // 5. Prefixed third-party credentials (`ghp_`, `sk-ant-`, `sk-`, `AKIA`, `AIza`, `xox*`, raw JWT).
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_token_char(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_token_char(bytes[i]) {
            i += 1;
        }
        let tok = &text[start..i];
        if tok.len() >= 16
            && let Some((rule_id, _)) = match_credential_token(tok)
        {
            spans.push((start, i, rule_id));
        }
    }

    spans.retain(|&(start, end, _)| {
        start < end
            && end <= text.len()
            && text.is_char_boundary(start)
            && text.is_char_boundary(end)
    });
    if spans.is_empty() {
        return text.to_string();
    }
    spans.sort_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
    let mut merged: Vec<(usize, usize, &'static str)> = Vec::with_capacity(spans.len());
    for (start, end, rule) in spans {
        if let Some(last) = merged.last_mut()
            && start < last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end, rule));
        }
    }
    let mut out = text.to_string();
    for (start, end, rule) in merged.into_iter().rev() {
        out.replace_range(start..end, &format!("[REDACTED:{rule}]"));
    }
    out
}

/// Finds the byte offset of the first unescaped `"` at or after `from`, used to bound unclosed
/// PEM blocks inside JSON strings without breaking surrounding JSON syntax (`WO-160` P1-12).
fn find_unescaped_quote(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut backslashes = 0usize;
            let mut k = i;
            while k > from && bytes[k - 1] == b'\\' {
                backslashes += 1;
                k -= 1;
            }
            if backslashes % 2 == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}
