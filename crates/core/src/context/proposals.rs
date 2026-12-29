//! Active context proposal domain types, fixed approval rule constants, topic/alias
//! normalization, and secret-scanned payload validation (`WO-164`).
//!
//! Security & product invariants:
//! - The model may ONLY propose durable facts or metadata-only credential guides; human approval
//!   is strictly required before anything enters `pinned_facts` or `project_credential_guides`.
//! - Host fixed approval rule (`<= 320 B` UTF-8) is generated purely from the thread's
//!   `PREF_LONG_SESSION_ENABLED_THREADS_JSON` toggle and is NEVER written as a `pinned_facts` row.
//! - Every proposal & human correction passes `secrets.rs` scanning before persistence.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::context::facts::{FactKind, FactScopeKind};
use crate::context::secrets::{SecretBlockError, SecretSurface, ensure_no_managed_secret};
use crate::peer::sha256_hex;

/// Monotonic version of the host-generated fixed approval rule (`WO-164`).
pub const CONTEXT_APPROVAL_RULE_VERSION: i64 = 1;

/// Maximum UTF-8 byte budget for the fixed approval rule text (`<= 320 B`).
pub const MAX_CONTEXT_APPROVAL_RULE_BYTES: usize = 320;

/// Maximum UTF-8 byte length for a normalized `topic_key` or credential `alias`.
pub const MAX_CONTEXT_MERGE_KEY_BYTES: usize = 96;

/// Maximum UTF-8 byte length for a single proposal's fact content or credential text field.
pub const MAX_PROPOSAL_CONTENT_BYTES: usize = 2048;

/// Maximum UTF-8 byte length accepted for a single `context propose` JSON payload.
pub const MAX_PROPOSAL_REQUEST_BYTES: usize = 8192;

/// Anti-spam cap on simultaneous pending proposals per thread.
pub const MAX_PENDING_PROPOSALS_PER_THREAD: usize = 20;

/// Anti-spam rolling window (ms) for proposal creation rate limiting per thread.
pub const PROPOSAL_RATE_LIMIT_WINDOW_MS: i64 = 60_000;

/// Maximum new proposals accepted per thread inside [`PROPOSAL_RATE_LIMIT_WINDOW_MS`].
pub const MAX_PROPOSALS_PER_WINDOW: usize = 12;

/// Host-managed fixed approval rule injected into dynamic context whenever a thread enables
/// long-session optimization (`<= 320 B` UTF-8). Never sent via Agy custom systemPrompt.
pub const CONTEXT_APPROVAL_FIXED_RULE_TEXT: &str =
    "【固定规则】发现用户确认或纠正的长期约束、关键事实、验收标准或凭证用法时，主动提交保留建议；同事件复用 topic_key，凭证复用 alias。仅提交无密钥元数据，待审期间继续工作，勿重复提议。详见 p4d-delegation 或 context propose --help。";

/// Concise one-shot stop notice sent on the next ordinary turn after a user disables
/// long-session optimization on a thread that previously received the fixed approval rule.
pub const CONTEXT_APPROVAL_STOP_NOTICE_TEXT: &str =
    "【固定规则停用】本会话已关闭超长会话优化，请停止提交保留建议；已批准的必留事实与凭证指引继续有效。";

fn default_require_approval_true() -> bool {
    true
}

/// Discriminator for a persisted context proposal row (`context_proposals.proposal_kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextProposalKind {
    Fact,
    CredentialGuide,
}

impl ContextProposalKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::CredentialGuide => "credential_guide",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fact" => Some(Self::Fact),
            "credential_guide" => Some(Self::CredentialGuide),
            _ => None,
        }
    }
}

/// Lifecycle state of a persisted context proposal (`context_proposals.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextProposalStatus {
    Pending,
    Approved,
    Ignored,
    Superseded,
    Expired,
}

impl ContextProposalStatus {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Ignored => "ignored",
            Self::Superseded => "superseded",
            Self::Expired => "expired",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "ignored" => Some(Self::Ignored),
            "superseded" => Some(Self::Superseded),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

/// Structured proposal body submitted by a model for human review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextProposalPayload {
    Fact {
        topic_key: String,
        fact_kind: FactKind,
        content: String,
        suggested_scope: FactScopeKind,
    },
    CredentialGuide {
        alias: String,
        purpose: String,
        #[serde(default)]
        allowed_actions: Vec<String>,
        #[serde(default)]
        usage_hint: String,
        #[serde(default = "default_require_approval_true")]
        require_approval: bool,
    },
}

impl ContextProposalPayload {
    pub const fn kind(&self) -> ContextProposalKind {
        match self {
            Self::Fact { .. } => ContextProposalKind::Fact,
            Self::CredentialGuide { .. } => ContextProposalKind::CredentialGuide,
        }
    }

    pub fn merge_key(&self) -> &str {
        match self {
            Self::Fact { topic_key, .. } => topic_key.as_str(),
            Self::CredentialGuide { alias, .. } => alias.as_str(),
        }
    }

    pub const fn suggested_scope(&self) -> FactScopeKind {
        match self {
            Self::Fact {
                suggested_scope, ..
            } => *suggested_scope,
            Self::CredentialGuide { .. } => FactScopeKind::Project,
        }
    }
}

/// Persisted proposal awaiting (or resolved by) human decision (`context_proposals`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextProposal {
    pub proposal_id: String,
    pub thread_id: String,
    pub project_id: String,
    pub proposal_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_item_seq: Option<i64>,
    pub payload: ContextProposalPayload,
    pub status: ContextProposalStatus,
    pub created_at_ms: i64,
}

/// Optimistic concurrency target previewed by the human before confirming an approval decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ExpectedContextTarget {
    /// Human previewed that no active record currently exists for the target scope + key.
    Missing,
    /// Human previewed an existing active record `(record_id, revision)` that will be superseded/updated.
    Existing { record_id: String, revision: i64 },
}

/// Final human decision (including any inline corrections) applied to a pending proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ContextProposalDecision {
    KeepFact {
        scope: FactScopeKind,
        topic_key: String,
        fact_kind: FactKind,
        content: String,
    },
    RegisterCredentialGuide {
        alias: String,
        purpose: String,
        #[serde(default)]
        allowed_actions: Vec<String>,
        #[serde(default)]
        usage_hint: String,
        require_approval: bool,
    },
    Ignore,
}

/// Validation failure separating structural input errors (`400`) from secret blocks (`403`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalValidationError {
    Invalid(String),
    SecretDetected(SecretBlockError),
}

impl fmt::Display for ProposalValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) => f.write_str(msg),
            Self::SecretDetected(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ProposalValidationError {}

impl From<SecretBlockError> for ProposalValidationError {
    fn from(value: SecretBlockError) -> Self {
        Self::SecretDetected(value)
    }
}

/// Normalizes and validates a stable event `topic_key` (`1..=96` UTF-8 bytes, ASCII lowercased,
/// letters/digits/CJK/`. _ - /`, zero whitespace/control chars, secret-scanned).
pub fn normalize_topic_key(raw: &str) -> Result<String, ProposalValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProposalValidationError::Invalid(
            "topic_key 不能为空（请使用稳定事件主题键，例如 dev.api.port）".into(),
        ));
    }
    let mut normalized = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if ch.is_control() || ch.is_whitespace() {
            return Err(ProposalValidationError::Invalid(
                "topic_key 禁止包含空白或控制字符".into(),
            ));
        }
        let mapped = if ch.is_ascii_alphabetic() {
            ch.to_ascii_lowercase()
        } else {
            ch
        };
        let allowed = mapped.is_alphanumeric() || matches!(mapped, '.' | '_' | '-' | '/');
        if !allowed {
            return Err(ProposalValidationError::Invalid(format!(
                "topic_key 包含非法字符 '{ch}'（仅允许字母、数字、汉字及 . _ - /）"
            )));
        }
        normalized.push(mapped);
    }
    if normalized.len() > MAX_CONTEXT_MERGE_KEY_BYTES {
        return Err(ProposalValidationError::Invalid(format!(
            "topic_key 超出 {MAX_CONTEXT_MERGE_KEY_BYTES} B 上限（当前 {} B）",
            normalized.len()
        )));
    }
    ensure_no_managed_secret(&normalized, SecretSurface::PinnedFact)?;
    Ok(normalized)
}

/// Normalizes and validates a metadata-only credential guide `alias` (trimmed, preserves original
/// case to match SQLite `UNIQUE(project_id, alias)`, `1..=96` UTF-8 bytes, secret-scanned).
pub fn normalize_credential_alias(raw: &str) -> Result<String, ProposalValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProposalValidationError::Invalid("凭证 alias 不能为空".into()));
    }
    if trimmed.len() > MAX_CONTEXT_MERGE_KEY_BYTES {
        return Err(ProposalValidationError::Invalid(format!(
            "凭证 alias 超出 {MAX_CONTEXT_MERGE_KEY_BYTES} B 上限（当前 {} B）",
            trimmed.len()
        )));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ProposalValidationError::Invalid(
            "凭证 alias 禁止包含空白或控制字符".into(),
        ));
    }
    ensure_no_managed_secret(trimmed, SecretSurface::CredentialGuide)?;
    Ok(trimmed.to_string())
}

/// Normalizes, validates, and secret-scans credential guide metadata fields.
///
/// When `force_require_approval` is `true` (all model-submitted proposals), `require_approval` is
/// forced to `true` so models can never disable human execution approval.
pub fn normalize_credential_guide_fields(
    alias: &str,
    purpose: &str,
    allowed_actions: &[String],
    usage_hint: &str,
    require_approval: bool,
    force_require_approval: bool,
) -> Result<(String, String, Vec<String>, String, bool), ProposalValidationError> {
    let norm_alias = normalize_credential_alias(alias)?;
    let norm_purpose = purpose.trim().to_string();
    if norm_purpose.is_empty() {
        return Err(ProposalValidationError::Invalid("凭证用途 purpose 不能为空".into()));
    }
    if norm_purpose.len() > MAX_PROPOSAL_CONTENT_BYTES {
        return Err(ProposalValidationError::Invalid(format!(
            "凭证用途 purpose 超出 {MAX_PROPOSAL_CONTENT_BYTES} B 上限"
        )));
    }
    let norm_hint = usage_hint.trim().to_string();
    if norm_hint.len() > MAX_PROPOSAL_CONTENT_BYTES {
        return Err(ProposalValidationError::Invalid(format!(
            "凭证使用指引 usage_hint 超出 {MAX_PROPOSAL_CONTENT_BYTES} B 上限"
        )));
    }
    let mut norm_actions = Vec::new();
    for action in allowed_actions {
        let cleaned = action.trim();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.len() > 256 {
            return Err(ProposalValidationError::Invalid(
                "单条 allowed_actions 超出 256 B 上限".into(),
            ));
        }
        if !norm_actions.iter().any(|existing| existing == cleaned) {
            norm_actions.push(cleaned.to_string());
        }
        if norm_actions.len() > 24 {
            return Err(ProposalValidationError::Invalid(
                "allowed_actions 最多允许 24 项".into(),
            ));
        }
    }
    let scan_blob = format!(
        "{norm_alias}\n{norm_purpose}\n{}\n{norm_hint}",
        norm_actions.join("\n")
    );
    ensure_no_managed_secret(&scan_blob, SecretSurface::CredentialGuide)?;
    let effective_approval = if force_require_approval {
        true
    } else {
        require_approval
    };
    Ok((
        norm_alias,
        norm_purpose,
        norm_actions,
        norm_hint,
        effective_approval,
    ))
}

/// Validates and normalizes a model-submitted [`ContextProposalPayload`].
///
/// Enforces `require_approval = true` on model credential guide proposals and runs `secrets.rs`.
pub fn normalize_model_proposal_payload(
    payload: ContextProposalPayload,
) -> Result<ContextProposalPayload, ProposalValidationError> {
    match payload {
        ContextProposalPayload::Fact {
            topic_key,
            fact_kind,
            content,
            suggested_scope,
        } => {
            let norm_key = normalize_topic_key(&topic_key)?;
            let norm_content = content.trim().to_string();
            if norm_content.is_empty() {
                return Err(ProposalValidationError::Invalid("必留事实 content 不能为空".into()));
            }
            if norm_content.len() > MAX_PROPOSAL_CONTENT_BYTES {
                return Err(ProposalValidationError::Invalid(format!(
                    "必留事实 content 超出 {MAX_PROPOSAL_CONTENT_BYTES} B 上限"
                )));
            }
            ensure_no_managed_secret(&norm_content, SecretSurface::PinnedFact)?;
            Ok(ContextProposalPayload::Fact {
                topic_key: norm_key,
                fact_kind,
                content: norm_content,
                suggested_scope,
            })
        }
        ContextProposalPayload::CredentialGuide {
            alias,
            purpose,
            allowed_actions,
            usage_hint,
            require_approval,
        } => {
            let (norm_alias, norm_purpose, norm_actions, norm_hint, eff_approval) =
                normalize_credential_guide_fields(
                    &alias,
                    &purpose,
                    &allowed_actions,
                    &usage_hint,
                    require_approval,
                    true,
                )?;
            Ok(ContextProposalPayload::CredentialGuide {
                alias: norm_alias,
                purpose: norm_purpose,
                allowed_actions: norm_actions,
                usage_hint: norm_hint,
                require_approval: eff_approval,
            })
        }
    }
}

/// Computes a deterministic canonical SHA-256 digest over a normalized [`ContextProposalPayload`]
/// for `(thread_id, request_id)` idempotency & conflict detection and ignore suppression.
pub fn canonical_proposal_payload_digest(payload: &ContextProposalPayload) -> String {
    let encoded = serde_json::to_vec(payload).unwrap_or_default();
    sha256_hex(&encoded)
}
