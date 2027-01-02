//! SQLite v23 persistence for frozen prefixes, thread context states, compaction dedupe ledger,
//! durable pinned facts, two-phase fact delivery receipts, project context profiles, metadata-only
//! credential guides, scoped delegation briefs, and three-phase delegation verifications (`WO-160`).

use std::collections::HashSet;
use std::fmt;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::context::{
    CONTEXT_APPROVAL_RULE_VERSION, CapabilityProfile, ContextProposal, ContextProposalDecision,
    ContextProposalKind, ContextProposalPayload, ContextProposalStatus, CredentialGuideSummary,
    EffectiveContextSet, ExpectedContextTarget, FactKind, FactScopeKind, FactStatus,
    FrozenPrefixRecord, GlobalDelegationRoutes, MAX_PENDING_PROPOSALS_PER_THREAD,
    MAX_PROPOSAL_CONTENT_BYTES, MAX_PROPOSALS_PER_WINDOW, PROPOSAL_RATE_LIMIT_WINDOW_MS,
    PinnedFact, ProjectDelegationOverride, ProposalValidationError, RevokedFactNotice,
    SecretSurface, canonical_proposal_payload_digest, ensure_no_managed_secret,
    normalize_credential_guide_fields, normalize_model_proposal_payload, normalize_topic_key,
    resolve_effective_facts,
};
use crate::model::{HarnessKind, ThinkingLevel};
use crate::peer::sha256_hex;

use super::{
    PREF_DELEGATION_ROUTES_JSON, PREF_LONG_SESSION_ENABLED_THREADS_JSON, StoreError, WorkbenchDb,
    next_unique_id,
};

/// Atomic multi-field thread config + optional permission mode + optional deferred native
/// session binding & cross-family `native_epoch` advance in a single SQLite `IMMEDIATE`
/// transaction (`P1-R6-04`).
#[derive(Debug, Clone, Copy)]
pub struct AtomicThreadConfigCommit<'a> {
    pub thread_id: &'a str,
    pub update_config: bool,
    pub model_id: Option<&'a str>,
    pub thinking_level: Option<ThinkingLevel>,
    pub permission_mode: Option<&'a str>,
    pub bind_native_session_id: Option<&'a str>,
    pub reset_model_family: bool,
}

/// Agy billing provenance classification (`default_agent_clean` vs `legacy_custom_prompt_unknown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyBillingProvenance {
    #[default]
    DefaultAgentClean,
    LegacyCustomPromptUnknown,
}

impl AgyBillingProvenance {
    pub const fn code(self) -> &'static str {
        match self {
            Self::DefaultAgentClean => "default_agent_clean",
            Self::LegacyCustomPromptUnknown => "legacy_custom_prompt_unknown",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "default_agent_clean" => Self::DefaultAgentClean,
            _ => Self::LegacyCustomPromptUnknown,
        }
    }
}

/// Honest observability mode for compaction / context tracking on a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextObservabilityMode {
    #[default]
    NativeEvent,
    NativeDbStep,
    ManualOnly,
    OpaqueConservative,
}

impl ContextObservabilityMode {
    pub const fn code(self) -> &'static str {
        match self {
            Self::NativeEvent => "native_event",
            Self::NativeDbStep => "native_db_step",
            Self::ManualOnly => "manual_only",
            Self::OpaqueConservative => "opaque_conservative",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "native_event" => Self::NativeEvent,
            "native_db_step" => Self::NativeDbStep,
            "manual_only" => Self::ManualOnly,
            "opaque_conservative" => Self::OpaqueConservative,
            _ => Self::ManualOnly,
        }
    }
}

/// Delivery status persisted on `thread_context_states.delivery_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextDeliveryStatus {
    Synced,
    #[default]
    Pending,
    Unknown,
    ConservativeRepeat,
}

impl ContextDeliveryStatus {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
            Self::ConservativeRepeat => "conservative_repeat",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "synced" => Self::Synced,
            "pending" => Self::Pending,
            "unknown" => Self::Unknown,
            "conservative_repeat" => Self::ConservativeRepeat,
            _ => Self::Pending,
        }
    }
}

/// Persisted per-thread context state (`thread_context_states`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadContextStateRecord {
    pub thread_id: String,
    pub native_session_id: Option<String>,
    pub native_epoch: i64,
    pub frozen_prefix_hash: Option<String>,
    pub template_version: i64,
    pub compaction_generation: i64,
    pub max_observed_agy_compaction_step: Option<i64>,
    pub agy_bootstrap_delivered_epoch: Option<i64>,
    pub agy_bootstrap_delivered_generation: Option<i64>,
    pub agy_billing_provenance: AgyBillingProvenance,
    pub observability_mode: ContextObservabilityMode,
    pub thread_facts_revision: i64,
    pub delivered_facts_revision: i64,
    pub delivered_project_facts_revision: i64,
    pub delivered_project_profile_revision: i64,
    pub delivered_effective_digest: Option<String>,
    pub sidecar_synced_epoch: Option<i64>,
    pub sidecar_synced_native_session_id: Option<String>,
    pub sidecar_synced_digest: Option<String>,
    pub pi_last_leaf_id: Option<String>,
    pub native_prefix_invalidated_reason: Option<String>,
    pub delivery_status: ContextDeliveryStatus,
    pub pending_relay_excerpt: Option<String>,
    pub pending_relay_epoch: Option<i64>,
    #[serde(default)]
    pub approval_stop_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_context_tool_sid: Option<String>,
    pub updated_at_ms: i64,
}

/// Structured error returned by WO-164 proposal and human-correction mutations, mapping 1:1
/// onto the HTTP-style CLI / dynamic-tool error contract (§6.2).
#[derive(Debug)]
pub enum ContextMutationError {
    InvalidProposal(String),
    OptimizationDisabled(String),
    ReadOnlyReviewForbidden(String),
    SecretDetected(String),
    NotFound(String),
    StaleProposal(String),
    RevisionConflict(String),
    RequestIdConflict(String),
    ProposalTooLarge(String),
    BudgetExceeded(String),
    RateLimitReached(String),
    Store(StoreError),
}

impl ContextMutationError {
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::InvalidProposal(_) => 400,
            Self::OptimizationDisabled(_)
            | Self::ReadOnlyReviewForbidden(_)
            | Self::SecretDetected(_) => 403,
            Self::NotFound(_) => 404,
            Self::StaleProposal(_)
            | Self::RevisionConflict(_)
            | Self::RequestIdConflict(_) => 409,
            Self::ProposalTooLarge(_) => 413,
            Self::BudgetExceeded(_) => 422,
            Self::RateLimitReached(_) => 429,
            Self::Store(_) => 500,
        }
    }

    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::InvalidProposal(_) => "invalid_proposal",
            Self::OptimizationDisabled(_) => "context_optimization_disabled",
            Self::ReadOnlyReviewForbidden(_) => "readonly_review_tool_forbidden",
            Self::SecretDetected(_) => "secret_detected",
            Self::NotFound(_) => "not_found",
            Self::StaleProposal(_) => "stale_proposal",
            Self::RevisionConflict(_) => "revision_conflict",
            Self::RequestIdConflict(_) => "request_id_conflict",
            Self::ProposalTooLarge(_) => "proposal_too_large",
            Self::BudgetExceeded(_) => "context_budget_exceeded",
            Self::RateLimitReached(_) => "proposal_limit_reached",
            Self::Store(_) => "store_error",
        }
    }
}

impl fmt::Display for ContextMutationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProposal(m)
            | Self::OptimizationDisabled(m)
            | Self::ReadOnlyReviewForbidden(m)
            | Self::SecretDetected(m)
            | Self::NotFound(m)
            | Self::StaleProposal(m)
            | Self::RevisionConflict(m)
            | Self::RequestIdConflict(m)
            | Self::ProposalTooLarge(m)
            | Self::BudgetExceeded(m)
            | Self::RateLimitReached(m) => f.write_str(m),
            Self::Store(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for ContextMutationError {}

impl From<StoreError> for ContextMutationError {
    fn from(value: StoreError) -> Self {
        match value {
            StoreError::NotFound(msg) => Self::NotFound(msg),
            other => Self::Store(other),
        }
    }
}

impl From<rusqlite::Error> for ContextMutationError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Store(StoreError::Sqlite(value))
    }
}

impl From<serde_json::Error> for ContextMutationError {
    fn from(value: serde_json::Error) -> Self {
        Self::Store(StoreError::Json(value))
    }
}

impl From<ProposalValidationError> for ContextMutationError {
    fn from(value: ProposalValidationError) -> Self {
        match value {
            ProposalValidationError::Invalid(msg) => Self::InvalidProposal(msg),
            ProposalValidationError::SecretDetected(err) => Self::SecretDetected(err.to_string()),
        }
    }
}

/// Parameters for creating or superseding a model-submitted context proposal (`WO-164`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposeContextParams {
    pub thread_id: String,
    pub project_id: String,
    pub request_id: String,
    pub payload: ContextProposalPayload,
    pub source_item_id: Option<String>,
    pub source_item_seq: Option<i64>,
}

/// Outcome of [`WorkbenchDb::propose_context`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposeContextOutcome {
    Pending {
        proposal: ContextProposal,
        superseded_count: usize,
        affected_thread_ids: Vec<String>,
    },
    Duplicate {
        proposal_id: String,
        proposal_seq: i64,
        status: ContextProposalStatus,
    },
    AlreadyActive {
        superseded_count: usize,
        affected_thread_ids: Vec<String>,
    },
    Suppressed {
        reason: String,
    },
}

/// Parameters for applying a human decision (approve with optional edits, or ignore) to a
/// pending context proposal (`WO-164` §5.7 / §7.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveContextProposalParams {
    pub thread_id: String,
    pub proposal_id: String,
    pub expected_proposal_seq: i64,
    pub expected_target: ExpectedContextTarget,
    pub decision: ContextProposalDecision,
}

/// Outcome of a human proposal resolution or in-place archived fact/guide edit (`WO-164`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMutationResult {
    pub project_id: String,
    pub affected_thread_ids: Vec<String>,
    pub resolved_fact: Option<PinnedFact>,
    pub resolved_guide: Option<CredentialGuideSummary>,
    pub superseded_proposal_ids: Vec<String>,
}

/// Persisted project context profile (`project_context_profiles`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectContextProfileRecord {
    pub project_id: String,
    pub conventions_text: String,
    pub conventions_revision: i64,
    pub project_facts_revision: i64,
    pub guides_revision: i64,
    pub worktree_policy_revision: i64,
    pub delegation_override: ProjectDelegationOverride,
    pub updated_at_ms: i64,
}

impl ProjectContextProfileRecord {
    pub fn combined_profile_revision(&self) -> i64 {
        self.conventions_revision
            .saturating_add(self.guides_revision)
            .saturating_add(self.worktree_policy_revision)
    }
}

/// Receipt lifecycle state (`fact_delivery_receipts.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactReceiptState {
    Staged,
    Dispatched,
    Accepted,
    AcceptedStale,
    Unknown,
    Failed,
    Superseded,
}

impl FactReceiptState {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Dispatched => "dispatched",
            Self::Accepted => "accepted",
            Self::AcceptedStale => "accepted_stale",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::Superseded => "superseded",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "staged" => Some(Self::Staged),
            "dispatched" => Some(Self::Dispatched),
            "accepted" => Some(Self::Accepted),
            "accepted_stale" => Some(Self::AcceptedStale),
            "unknown" => Some(Self::Unknown),
            "failed" => Some(Self::Failed),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

/// Persisted fact delivery receipt (`fact_delivery_receipts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactDeliveryReceiptRecord {
    pub receipt_id: String,
    pub thread_id: String,
    pub native_epoch: i64,
    pub native_session_id: Option<String>,
    pub attempt_id: String,
    pub connection_generation: Option<i64>,
    pub compaction_generation: i64,
    pub thread_facts_revision: i64,
    pub project_facts_revision: i64,
    pub project_profile_revision: i64,
    pub effective_digest: String,
    pub fact_ids: Vec<String>,
    pub payload_sha256: String,
    pub payload_bytes: usize,
    pub channel: String,
    pub request_ref: Option<String>,
    pub native_message_id: Option<String>,
    pub state: FactReceiptState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Outcome of recording a single compaction event into `thread_compaction_events` (`R3-P1-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionRecordOutcome {
    /// Exact replay of an already-recorded compaction event (0 generation increment).
    Duplicate,
    /// Dual-source event paired with its existing counterpart (e.g. Codex `contextCompaction` +
    /// `thread/compacted`, or Agy manual `/compact` + DB step) — 0 extra generation increment.
    PairedNoIncrement { compaction_generation: i64 },
    /// Brand-new compaction observed; `compaction_generation` incremented by 1.
    Incremented { new_generation: i64 },
}

/// Outcome of reconciling Pi's active-branch compaction entries root->leaf (`R3-P1-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PiCompactionReconcileOutcome {
    pub baseline_watermarked: usize,
    pub newly_incremented: usize,
    pub compaction_generation: i64,
}

/// Result of two-phase conditional receipt confirmation (`R3-P1-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptConfirmOutcome {
    /// Phase 1 identity/in-flight gate failed (terminal receipt, wrong attempt_id, wrong thread,
    /// wrong connection_generation, or `unknown` receipt) -> silently ignored with zero DB writes!
    Ignored,
    /// Phase 1 + Phase 2 freshness passed -> `dispatched -> accepted` and `thread_context_states` synced.
    Accepted,
    /// Phase 1 passed, Phase 2 freshness stale -> `dispatched -> accepted_stale`; `thread_context_states` untouched.
    AcceptedStale,
}

/// Parameters for staging a new fact delivery receipt prior to external wire write.
#[derive(Debug, Clone)]
pub struct StageFactReceiptParams {
    pub receipt_id: Option<String>,
    pub thread_id: String,
    pub native_epoch: i64,
    pub native_session_id: Option<String>,
    pub attempt_id: String,
    pub connection_generation: Option<i64>,
    pub compaction_generation: i64,
    pub thread_facts_revision: i64,
    pub project_facts_revision: i64,
    pub project_profile_revision: i64,
    pub effective_digest: String,
    pub fact_ids: Vec<String>,
    pub payload_sha256: String,
    pub payload_bytes: usize,
    pub channel: String,
    pub request_ref: Option<String>,
}

/// Parameters for confirming an in-flight `dispatched` receipt via the two-phase gate.
#[derive(Debug, Clone)]
pub struct ConfirmFactReceiptParams {
    pub receipt_id: String,
    pub thread_id: String,
    pub expected_attempt_id: String,
    pub live_connection_generation: Option<i64>,
    pub current_effective_set: EffectiveContextSet,
    pub native_message_id: Option<String>,
    pub agy_bootstrap_included: bool,
}

/// Scoped task brief record (`delegation_briefs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationBriefRecord {
    pub brief_id: String,
    pub workspace_id: String,
    pub owner_thread_id: Option<String>,
    pub bound_delegation_id: Option<String>,
    pub child_thread_id: Option<String>,
    pub route_kind: String,
    pub revision: i64,
    pub title: String,
    pub content: String,
    pub acceptance_criteria: Vec<String>,
    pub content_sha256: String,
    pub revoked_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Phase 1 parameters for creating a `pending` verification baseline (`delegation_verifications`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateVerificationBaselineParams {
    pub execution_delegation_id: String,
    pub execution_thread_id: String,
    pub execution_cwd: String,
    pub execution_worktree_branch: Option<String>,
    pub execution_result_cursor_seq: i64,
    pub execution_result_item_id: String,
    pub execution_result_sha256: String,
    pub execution_turn_ref: Option<String>,
    pub requirements_revision: i64,
    pub brief_id: Option<String>,
    pub brief_digest: Option<String>,
    pub workspace_content_fingerprint: String,
    pub actual_execution_model: Option<String>,
    pub require_distinct_model: bool,
}

/// Phase 2 parameters for submitting a candidate review verdict during an active review turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitCandidateVerdictParams {
    pub verification_id: String,
    pub caller_thread_id: String,
    pub review_turn_id: Option<String>,
    pub review_connection_gen: Option<i64>,
    pub status: String,
    pub summary: String,
    pub evidence_json: Option<String>,
}

/// Phase 3 parameters for atomically finalizing a pending verification after clean `TurnCompleted`
/// + background `end_fingerprint` computation (`WO-160`, `R3-P1-05`, `R4-P1-04`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeVerificationParams {
    pub verification_id: String,
    pub end_workspace_fingerprint: Result<String, String>,
    pub expected_frozen_turn_id: Option<String>,
    pub expected_frozen_connection_gen: Option<i64>,
}

/// Three-phase independent review verification contract record (`delegation_verifications`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationVerificationRecord {
    pub verification_id: String,
    pub execution_delegation_id: String,
    pub execution_thread_id: String,
    pub execution_cwd: String,
    pub execution_worktree_branch: Option<String>,
    pub execution_result_cursor_seq: i64,
    pub execution_result_item_id: String,
    pub execution_result_sha256: String,
    pub execution_turn_ref: Option<String>,
    pub requirements_revision: i64,
    pub brief_id: Option<String>,
    pub brief_digest: Option<String>,
    pub workspace_content_fingerprint: String,
    pub review_delegation_id: Option<String>,
    pub review_thread_id: Option<String>,
    pub actual_execution_model: Option<String>,
    pub actual_review_model: Option<String>,
    pub require_distinct_model: bool,
    pub candidate_verdict_status: Option<String>,
    pub candidate_verdict_summary: Option<String>,
    pub candidate_verdict_evidence_json: Option<String>,
    pub candidate_submitted_by: Option<String>,
    pub candidate_submitted_at_ms: Option<i64>,
    pub candidate_review_turn_id: Option<String>,
    pub candidate_review_connection_gen: Option<i64>,
    pub candidate_frozen_at_ms: Option<i64>,
    pub tripwire_reason: Option<String>,
    pub verdict_status: String,
    pub verdict_summary: Option<String>,
    pub verdict_evidence_json: Option<String>,
    pub verdict_submitted_by: Option<String>,
    pub verdict_finalized_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

fn ensure_thread_context_state_in_tx(
    tx: &Transaction<'_>,
    thread_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let thread_row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT harness, native_session_id FROM threads WHERE id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((harness_raw, native_sid)) = thread_row else {
        return Err(StoreError::NotFound(format!("thread '{thread_id}' not found")));
    };
    let obs = if harness_raw.eq_ignore_ascii_case("agy") {
        ContextObservabilityMode::ManualOnly.code()
    } else {
        ContextObservabilityMode::NativeEvent.code()
    };
    tx.execute(
        "INSERT OR IGNORE INTO thread_context_states (
            thread_id, native_session_id, native_epoch, template_version, compaction_generation,
            agy_billing_provenance, observability_mode, delivery_status, updated_at_ms
         ) VALUES (?1, ?2, 1, 1, 0, 'default_agent_clean', ?3, 'pending', ?4)",
        params![thread_id, native_sid, obs, now_ms],
    )?;
    Ok(())
}

fn ensure_project_context_profile_in_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
        params![project_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(StoreError::NotFound(format!("project '{project_id}' not found")));
    }
    tx.execute(
        "INSERT OR IGNORE INTO project_context_profiles (project_id, updated_at_ms)
         VALUES (?1, ?2)",
        params![project_id, now_ms],
    )?;
    Ok(())
}

fn allocate_context_journal_seq_in_tx(
    tx: &Transaction<'_>,
    thread_id: Option<&str>,
    event_type: &str,
    payload: &serde_json::Value,
    now_ms: i64,
) -> Result<i64, StoreError> {
    let encoded = serde_json::to_string(payload)?;
    tx.execute(
        "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![thread_id, event_type, encoded, now_ms],
    )?;
    Ok(tx.last_insert_rowid())
}

fn is_long_session_enabled_in_conn(conn: &Connection, thread_id: &str) -> Result<bool, StoreError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM app_preferences WHERE key = ?1",
            params![PREF_LONG_SESSION_ENABLED_THREADS_JSON],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) else {
        return Ok(false);
    };
    Ok(list.iter().any(|id| id == thread_id))
}

fn read_pinned_fact_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PinnedFact> {
    let scope_raw: String = row.get(1)?;
    let kind_raw: String = row.get(5)?;
    let status_raw: String = row.get(10)?;
    Ok(PinnedFact {
        fact_id: row.get(0)?,
        scope_kind: FactScopeKind::from_code(&scope_raw).unwrap_or(FactScopeKind::Thread),
        thread_id: row.get(2)?,
        project_id: row.get(3)?,
        revision: row.get(4)?,
        fact_kind: FactKind::from_code(&kind_raw).unwrap_or(FactKind::TaskConstraint),
        content: row.get(6)?,
        byte_len: usize::try_from(row.get::<_, i64>(7)?.max(0)).unwrap_or(0),
        source_item_id: row.get(8)?,
        source_item_seq: row.get(9)?,
        status: FactStatus::from_code(&status_raw).unwrap_or(FactStatus::Active),
        superseded_by_fact_id: row.get(11)?,
        created_at_ms: row.get(12)?,
        updated_at_ms: row.get(13)?,
        topic_key: row.get(14)?,
        content_seq: row.get(15)?,
    })
}

fn read_context_proposal_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContextProposal> {
    let payload_json: String = row.get(6)?;
    let payload: ContextProposalPayload =
        serde_json::from_str(&payload_json).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        })?;
    let status_raw: String = row.get(7)?;
    Ok(ContextProposal {
        proposal_id: row.get(0)?,
        thread_id: row.get(1)?,
        project_id: row.get(2)?,
        proposal_seq: row.get(3)?,
        source_item_id: row.get(4)?,
        source_item_seq: row.get(5)?,
        payload,
        status: ContextProposalStatus::from_code(&status_raw)
            .unwrap_or(ContextProposalStatus::Expired),
        created_at_ms: row.get(8)?,
    })
}

fn read_thread_context_state_in_conn(
    conn: &Connection,
    thread_id: &str,
) -> Result<Option<ThreadContextStateRecord>, StoreError> {
    conn.query_row(
        "SELECT
            thread_id, native_session_id, native_epoch, frozen_prefix_hash,
            template_version, compaction_generation, max_observed_agy_compaction_step,
            agy_bootstrap_delivered_epoch, agy_bootstrap_delivered_generation,
            agy_billing_provenance, observability_mode,
            thread_facts_revision, delivered_facts_revision,
            delivered_project_facts_revision, delivered_project_profile_revision,
            delivered_effective_digest,
            sidecar_synced_epoch, sidecar_synced_native_session_id, sidecar_synced_digest,
            pi_last_leaf_id, native_prefix_invalidated_reason,
            delivery_status, pending_relay_excerpt, pending_relay_epoch, updated_at_ms,
            approval_stop_pending, codex_context_tool_sid
         FROM thread_context_states
         WHERE thread_id = ?1",
        params![thread_id],
        |row| {
            let prov_raw: String = row.get(9)?;
            let obs_raw: String = row.get(10)?;
            let status_raw: String = row.get(21)?;
            Ok(ThreadContextStateRecord {
                thread_id: row.get(0)?,
                native_session_id: row.get(1)?,
                native_epoch: row.get(2)?,
                frozen_prefix_hash: row.get(3)?,
                template_version: row.get(4)?,
                compaction_generation: row.get(5)?,
                max_observed_agy_compaction_step: row.get(6)?,
                agy_bootstrap_delivered_epoch: row.get(7)?,
                agy_bootstrap_delivered_generation: row.get(8)?,
                agy_billing_provenance: AgyBillingProvenance::from_code(&prov_raw),
                observability_mode: ContextObservabilityMode::from_code(&obs_raw),
                thread_facts_revision: row.get(11)?,
                delivered_facts_revision: row.get(12)?,
                delivered_project_facts_revision: row.get(13)?,
                delivered_project_profile_revision: row.get(14)?,
                delivered_effective_digest: row.get(15)?,
                sidecar_synced_epoch: row.get(16)?,
                sidecar_synced_native_session_id: row.get(17)?,
                sidecar_synced_digest: row.get(18)?,
                pi_last_leaf_id: row.get(19)?,
                native_prefix_invalidated_reason: row.get(20)?,
                delivery_status: ContextDeliveryStatus::from_code(&status_raw),
                pending_relay_excerpt: row.get(22)?,
                pending_relay_epoch: row.get(23)?,
                updated_at_ms: row.get(24)?,
                approval_stop_pending: row.get::<_, i64>(25)? != 0,
                codex_context_tool_sid: row.get(26)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn read_project_context_profile_in_conn(
    conn: &Connection,
    project_id: &str,
) -> Result<Option<ProjectContextProfileRecord>, StoreError> {
    conn.query_row(
        "SELECT
            project_id, conventions_text, conventions_revision, project_facts_revision,
            guides_revision, worktree_policy_revision,
            override_delegation_routes, execute_route_json, review_route_json, updated_at_ms
         FROM project_context_profiles
         WHERE project_id = ?1",
        params![project_id],
        |row| {
            let override_flag: i64 = row.get(6)?;
            let exec_json: Option<String> = row.get(7)?;
            let rev_json: Option<String> = row.get(8)?;
            let execute = exec_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            // `review_route_json` stores a small JSON wrapper `{ review_mode, review, require_distinct_review_model }`
            // or falls back to a raw `DelegationRouteSpec`.
            let (review_mode, review, require_distinct_review_model) = match rev_json.as_deref() {
                Some(raw) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
                        && val.get("review_mode").is_some()
                    {
                        let mode = val
                            .get("review_mode")
                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                        let spec = val
                            .get("review")
                            .and_then(|v| serde_json::from_value(v.clone()).ok());
                        let distinct = val
                            .get("require_distinct_review_model")
                            .and_then(|v| v.as_bool());
                        (mode, spec, distinct)
                    } else {
                        let spec = serde_json::from_str(raw).ok();
                        (None, spec, None)
                    }
                }
                None => (None, None, None),
            };
            Ok(ProjectContextProfileRecord {
                project_id: row.get(0)?,
                conventions_text: row.get(1)?,
                conventions_revision: row.get(2)?,
                project_facts_revision: row.get(3)?,
                guides_revision: row.get(4)?,
                worktree_policy_revision: row.get(5)?,
                delegation_override: ProjectDelegationOverride {
                    override_delegation_routes: override_flag != 0,
                    execute,
                    review_mode,
                    review,
                    require_distinct_review_model,
                },
                updated_at_ms: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

impl WorkbenchDb {
    /// Persists a content-addressed frozen static prefix (`session_prompt_prefixes`).
    pub fn upsert_prompt_prefix(
        &mut self,
        record: &FrozenPrefixRecord,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        ensure_no_managed_secret(&record.content, SecretSurface::FrozenPrefix)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        self.conn.execute(
            "INSERT OR IGNORE INTO session_prompt_prefixes (
                prefix_hash, harness, template_version, content, byte_len, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.prefix_hash,
                record.harness.code(),
                record.template_version,
                record.content,
                i64::try_from(record.byte_len).unwrap_or(i64::MAX),
                now_ms,
            ],
        )?;
        Ok(())
    }

    /// Reads a previously frozen prefix by SHA-256 `prefix_hash`.
    pub fn get_prompt_prefix(
        &self,
        prefix_hash: &str,
    ) -> Result<Option<FrozenPrefixRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT prefix_hash, harness, template_version, content, byte_len
                 FROM session_prompt_prefixes
                 WHERE prefix_hash = ?1",
                params![prefix_hash],
                |row| {
                    let harness_raw: String = row.get(1)?;
                    let harness = HarnessKind::from_code(&harness_raw).unwrap_or(HarnessKind::Codex);
                    Ok(FrozenPrefixRecord {
                        prefix_hash: row.get(0)?,
                        harness,
                        template_version: row.get(2)?,
                        content: row.get(3)?,
                        byte_len: usize::try_from(row.get::<_, i64>(4)?.max(0)).unwrap_or(0),
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Reads `thread_context_states` for `thread_id`, returning `None` if not yet initialized.
    pub fn get_thread_context_state(
        &self,
        thread_id: &str,
    ) -> Result<Option<ThreadContextStateRecord>, StoreError> {
        read_thread_context_state_in_conn(&self.conn, thread_id)
    }

    /// Ensures a `thread_context_states` row exists for `thread_id` and returns it.
    pub fn ensure_thread_context_state(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<ThreadContextStateRecord, StoreError> {
        let tx = self.conn.transaction()?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        tx.commit()?;
        read_thread_context_state_in_conn(&self.conn, thread_id)?
            .ok_or_else(|| StoreError::NotFound(format!("thread context state '{thread_id}'")))
    }

    /// Reads `threads.capability_profile` (`standard` | `readonly_review`).
    pub fn get_thread_capability_profile(
        &self,
        thread_id: &str,
    ) -> Result<Option<CapabilityProfile>, StoreError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT capability_profile FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.map(|s| CapabilityProfile::from_code(&s).unwrap_or_default()))
    }

    /// Sets `threads.capability_profile`. Once set to `ReadOnlyReview`, refuses downgrading back
    /// to `Standard` (one-way security lock).
    pub fn set_thread_capability_profile(
        &mut self,
        thread_id: &str,
        profile: CapabilityProfile,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let current = self
            .get_thread_capability_profile(thread_id)?
            .ok_or_else(|| StoreError::NotFound(format!("thread '{thread_id}' not found")))?;
        if current == CapabilityProfile::ReadOnlyReview && profile != CapabilityProfile::ReadOnlyReview
        {
            return Err(StoreError::InvalidInput(
                "只读验收会话已锁定 capability_profile=readonly_review，禁止降级或提权".into(),
            ));
        }
        self.conn.execute(
            "UPDATE threads SET capability_profile = ?1, updated_at_ms = ?2 WHERE id = ?3",
            params![profile.code(), now_ms, thread_id],
        )?;
        Ok(())
    }

    /// Adds a durable pinned fact for a thread or project, scanning for secrets and atomically
    /// incrementing `thread_facts_revision` or `project_facts_revision` (`T-09`, `T-15a`, `T-18`).
    #[allow(clippy::too_many_arguments)]
    pub fn add_pinned_fact(
        &mut self,
        scope_kind: FactScopeKind,
        thread_id: Option<&str>,
        project_id: Option<&str>,
        fact_kind: FactKind,
        content: &str,
        source_item_id: Option<&str>,
        source_item_seq: Option<i64>,
        now_ms: i64,
    ) -> Result<PinnedFact, StoreError> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput("固定事实内容不能为空".into()));
        }
        ensure_no_managed_secret(trimmed, SecretSurface::PinnedFact)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;

        match scope_kind {
            FactScopeKind::Thread => {
                if thread_id.is_none() || project_id.is_some() {
                    return Err(StoreError::InvalidInput(
                        "thread 作用域固定事实必须仅指定 thread_id".into(),
                    ));
                }
            }
            FactScopeKind::Project => {
                if project_id.is_none() || thread_id.is_some() {
                    return Err(StoreError::InvalidInput(
                        "project 作用域固定事实必须仅指定 project_id".into(),
                    ));
                }
            }
        }

        let fact_id = next_unique_id("fact", now_ms);
        let byte_len = trimmed.len();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let content_seq = allocate_context_journal_seq_in_tx(
            &tx,
            thread_id,
            "context.fact.added",
            &serde_json::json!({
                "fact_id": fact_id,
                "scope_kind": scope_kind.code(),
                "project_id": project_id,
                "revision": 1,
            }),
            now_ms,
        )?;
        match scope_kind {
            FactScopeKind::Thread => {
                let tid = thread_id.unwrap();
                ensure_thread_context_state_in_tx(&tx, tid, now_ms)?;
                tx.execute(
                    "UPDATE thread_context_states
                     SET thread_facts_revision = thread_facts_revision + 1,
                         sidecar_synced_digest = NULL,
                         delivery_status = 'pending',
                         updated_at_ms = ?1
                     WHERE thread_id = ?2",
                    params![now_ms, tid],
                )?;
            }
            FactScopeKind::Project => {
                let pid = project_id.unwrap();
                ensure_project_context_profile_in_tx(&tx, pid, now_ms)?;
                tx.execute(
                    "UPDATE project_context_profiles
                     SET project_facts_revision = project_facts_revision + 1,
                         updated_at_ms = ?1
                     WHERE project_id = ?2",
                    params![now_ms, pid],
                )?;
                tx.execute(
                    "UPDATE thread_context_states
                     SET sidecar_synced_digest = NULL,
                         delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                         updated_at_ms = ?1
                     WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                    params![now_ms, pid],
                )?;
            }
        }

        tx.execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9, 'active', NULL, ?10, ?10, NULL, ?11)",
            params![
                fact_id,
                scope_kind.code(),
                thread_id,
                project_id,
                fact_kind.code(),
                trimmed,
                i64::try_from(byte_len).unwrap_or(i64::MAX),
                source_item_id,
                source_item_seq,
                now_ms,
                content_seq,
            ],
        )?;
        // WO-160 (P1-06): Write-time 4096 B rendered budget hard gate inside the transaction so
        // oversized active fact sets roll back cleanly before commit (revocation is never gated).
        validate_pinned_fact_budget_in_tx(&tx, scope_kind, thread_id, project_id)?;
        tx.commit()?;

        self.get_pinned_fact(&fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}'")))
    }

    /// Updates an active pinned fact's text, incrementing its `revision`, `content_seq`, and
    /// scope revision (`T-18`, `WO-164`).
    pub fn update_pinned_fact(
        &mut self,
        fact_id: &str,
        new_content: &str,
        now_ms: i64,
    ) -> Result<PinnedFact, StoreError> {
        let trimmed = new_content.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput("固定事实内容不能为空".into()));
        }
        ensure_no_managed_secret(trimmed, SecretSurface::PinnedFact)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;

        let existing = self
            .get_pinned_fact(fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}' not found")))?;
        if existing.status != FactStatus::Active {
            return Err(StoreError::InvalidInput(
                "仅 active 状态的固定事实可编辑".into(),
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let content_seq = allocate_context_journal_seq_in_tx(
            &tx,
            existing.thread_id.as_deref(),
            "context.fact.updated",
            &serde_json::json!({
                "fact_id": fact_id,
                "scope_kind": existing.scope_kind.code(),
                "revision": existing.revision + 1,
            }),
            now_ms,
        )?;
        tx.execute(
            "UPDATE pinned_facts
             SET content = ?1,
                 byte_len = ?2,
                 revision = revision + 1,
                 content_seq = ?3,
                 updated_at_ms = ?4
             WHERE fact_id = ?5 AND status = 'active'",
            params![
                trimmed,
                i64::try_from(trimmed.len()).unwrap_or(i64::MAX),
                content_seq,
                now_ms,
                fact_id,
            ],
        )?;
        match existing.scope_kind {
            FactScopeKind::Thread => {
                if let Some(ref tid) = existing.thread_id {
                    ensure_thread_context_state_in_tx(&tx, tid, now_ms)?;
                    tx.execute(
                        "UPDATE thread_context_states
                         SET thread_facts_revision = thread_facts_revision + 1,
                             sidecar_synced_digest = NULL,
                             delivery_status = 'pending',
                             updated_at_ms = ?1
                         WHERE thread_id = ?2",
                        params![now_ms, tid],
                    )?;
                }
            }
            FactScopeKind::Project => {
                if let Some(ref pid) = existing.project_id {
                    ensure_project_context_profile_in_tx(&tx, pid, now_ms)?;
                    tx.execute(
                        "UPDATE project_context_profiles
                         SET project_facts_revision = project_facts_revision + 1,
                             updated_at_ms = ?1
                         WHERE project_id = ?2",
                        params![now_ms, pid],
                    )?;
                    tx.execute(
                        "UPDATE thread_context_states
                         SET sidecar_synced_digest = NULL,
                             delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                             updated_at_ms = ?1
                         WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                        params![now_ms, pid],
                    )?;
                }
            }
        }
        // WO-160 (P1-06): Enforce 4096 B rendered budget inside the update transaction too.
        validate_pinned_fact_budget_in_tx(
            &tx,
            existing.scope_kind,
            existing.thread_id.as_deref(),
            existing.project_id.as_deref(),
        )?;
        tx.commit()?;

        self.get_pinned_fact(fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}'")))
    }

    /// Revokes a pinned fact (`status = 'revoked'`), atomically bumping its scope revision and
    /// clearing `sidecar_synced_digest = NULL` (`T-09`, `T-18`, `R3-P1-02`).
    ///
    /// Revocation is NEVER blocked by rendered fact budget.
    pub fn revoke_pinned_fact(
        &mut self,
        fact_id: &str,
        now_ms: i64,
    ) -> Result<PinnedFact, StoreError> {
        let existing = self
            .get_pinned_fact(fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}' not found")))?;
        if existing.status == FactStatus::Revoked {
            return Ok(existing);
        }

        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE pinned_facts
             SET status = 'revoked',
                 updated_at_ms = ?1
             WHERE fact_id = ?2",
            params![now_ms, fact_id],
        )?;
        match existing.scope_kind {
            FactScopeKind::Thread => {
                if let Some(ref tid) = existing.thread_id {
                    ensure_thread_context_state_in_tx(&tx, tid, now_ms)?;
                    tx.execute(
                        "UPDATE thread_context_states
                         SET thread_facts_revision = thread_facts_revision + 1,
                             sidecar_synced_digest = NULL,
                             delivery_status = 'pending',
                             updated_at_ms = ?1
                         WHERE thread_id = ?2",
                        params![now_ms, tid],
                    )?;
                }
            }
            FactScopeKind::Project => {
                if let Some(ref pid) = existing.project_id {
                    ensure_project_context_profile_in_tx(&tx, pid, now_ms)?;
                    tx.execute(
                        "UPDATE project_context_profiles
                         SET project_facts_revision = project_facts_revision + 1,
                             updated_at_ms = ?1
                         WHERE project_id = ?2",
                        params![now_ms, pid],
                    )?;
                    tx.execute(
                        "UPDATE thread_context_states
                         SET sidecar_synced_digest = NULL,
                             delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                             updated_at_ms = ?1
                         WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                        params![now_ms, pid],
                    )?;
                }
            }
        }
        tx.commit()?;

        self.get_pinned_fact(fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}'")))
    }

    /// Reads one pinned fact by `fact_id`.
    pub fn get_pinned_fact(&self, fact_id: &str) -> Result<Option<PinnedFact>, StoreError> {
        read_pinned_fact_in_conn(&self.conn, fact_id)
    }

    /// Lists pinned facts for a thread (optionally only `active`).
    pub fn list_pinned_facts_for_thread(
        &self,
        thread_id: &str,
        active_only: bool,
    ) -> Result<Vec<PinnedFact>, StoreError> {
        list_pinned_facts_for_thread_in_conn(&self.conn, thread_id, active_only)
    }

    /// Lists pinned facts for a project (optionally only `active`).
    pub fn list_pinned_facts_for_project(
        &self,
        project_id: &str,
        active_only: bool,
    ) -> Result<Vec<PinnedFact>, StoreError> {
        list_pinned_facts_for_project_in_conn(&self.conn, project_id, active_only)
    }

    /// Reads `project_context_profiles` for `project_id`.
    pub fn get_project_context_profile(
        &self,
        project_id: &str,
    ) -> Result<Option<ProjectContextProfileRecord>, StoreError> {
        read_project_context_profile_in_conn(&self.conn, project_id)
    }

    /// Updates project conventions text (`<= 2048 B`, secret-scanned), bumping
    /// `conventions_revision` and marking affected threads out-of-sync (`T-15a`, `T-18`).
    pub fn upsert_project_conventions(
        &mut self,
        project_id: &str,
        conventions_text: &str,
        now_ms: i64,
    ) -> Result<ProjectContextProfileRecord, StoreError> {
        let trimmed = conventions_text.trim();
        if trimmed.len() > crate::context::MAX_PROJECT_CONVENTIONS_BYTES {
            return Err(StoreError::InvalidInput(format!(
                "项目约定超出 {} B 上限（当前 {} B）",
                crate::context::MAX_PROJECT_CONVENTIONS_BYTES,
                trimmed.len()
            )));
        }
        if !trimmed.is_empty() {
            ensure_no_managed_secret(trimmed, SecretSurface::ProjectConventions)
                .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        }
        let tx = self.conn.transaction()?;
        ensure_project_context_profile_in_tx(&tx, project_id, now_ms)?;
        tx.execute(
            "UPDATE project_context_profiles
             SET conventions_text = ?1,
                 conventions_revision = conventions_revision + 1,
                 updated_at_ms = ?2
             WHERE project_id = ?3",
            params![trimmed, now_ms, project_id],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET sidecar_synced_digest = NULL,
                 delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                 updated_at_ms = ?1
             WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
            params![now_ms, project_id],
        )?;
        tx.commit()?;
        read_project_context_profile_in_conn(&self.conn, project_id)?
            .ok_or_else(|| StoreError::NotFound(format!("project profile '{project_id}'")))
    }

    /// Persists optional per-project delegation routing overrides (`project_context_profiles`).
    pub fn set_project_delegation_override(
        &mut self,
        project_id: &str,
        override_cfg: &ProjectDelegationOverride,
        now_ms: i64,
    ) -> Result<ProjectContextProfileRecord, StoreError> {
        let exec_json = override_cfg
            .execute
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let rev_wrapper = serde_json::json!({
            "review_mode": override_cfg.review_mode,
            "review": override_cfg.review,
            "require_distinct_review_model": override_cfg.require_distinct_review_model,
        });
        let rev_json = Some(serde_json::to_string(&rev_wrapper)?);
        let tx = self.conn.transaction()?;
        ensure_project_context_profile_in_tx(&tx, project_id, now_ms)?;
        tx.execute(
            "UPDATE project_context_profiles
             SET override_delegation_routes = ?1,
                 execute_route_json = ?2,
                 review_route_json = ?3,
                 updated_at_ms = ?4
             WHERE project_id = ?5",
            params![
                if override_cfg.override_delegation_routes { 1_i64 } else { 0_i64 },
                exec_json,
                rev_json,
                now_ms,
                project_id,
            ],
        )?;
        tx.commit()?;
        read_project_context_profile_in_conn(&self.conn, project_id)?
            .ok_or_else(|| StoreError::NotFound(format!("project profile '{project_id}'")))
    }

    /// Creates or updates a metadata-only credential usage guide card (secret-scanned; NEVER stores
    /// plaintext secret values), bumping `guides_revision` (`T-15a`, `T-18`).
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_project_credential_guide(
        &mut self,
        project_id: &str,
        alias: &str,
        purpose: &str,
        allowed_actions: &[String],
        usage_hint: &str,
        require_approval: bool,
        now_ms: i64,
    ) -> Result<CredentialGuideSummary, StoreError> {
        let alias = alias.trim();
        let purpose = purpose.trim();
        let usage_hint = usage_hint.trim();
        if alias.is_empty() || purpose.is_empty() {
            return Err(StoreError::InvalidInput("凭证别名与用途均不能为空".into()));
        }
        let scan_blob = format!(
            "{alias}\n{purpose}\n{}\n{usage_hint}",
            allowed_actions.join("\n")
        );
        ensure_no_managed_secret(&scan_blob, SecretSurface::CredentialGuide)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;

        let actions_json = serde_json::to_string(allowed_actions)?;
        let guide_id = next_unique_id("cguide", now_ms);
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_project_context_profile_in_tx(&tx, project_id, now_ms)?;
        let content_seq = allocate_context_journal_seq_in_tx(
            &tx,
            None,
            "context.credential_guide.upserted",
            &serde_json::json!({
                "project_id": project_id,
                "alias": alias,
            }),
            now_ms,
        )?;
        tx.execute(
            "INSERT INTO project_credential_guides (
                guide_id, project_id, alias, purpose, allowed_actions_json,
                usage_hint, require_approval, revision, content_seq,
                revoked_at_ms, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, NULL, ?9, ?9)
             ON CONFLICT(project_id, alias) DO UPDATE SET
                purpose = excluded.purpose,
                allowed_actions_json = excluded.allowed_actions_json,
                usage_hint = excluded.usage_hint,
                require_approval = excluded.require_approval,
                revision = project_credential_guides.revision + 1,
                content_seq = excluded.content_seq,
                revoked_at_ms = NULL,
                updated_at_ms = excluded.updated_at_ms",
            params![
                guide_id,
                project_id,
                alias,
                purpose,
                actions_json,
                usage_hint,
                if require_approval { 1_i64 } else { 0_i64 },
                content_seq,
                now_ms,
            ],
        )?;
        tx.execute(
            "UPDATE project_context_profiles
             SET guides_revision = guides_revision + 1,
                 updated_at_ms = ?1
             WHERE project_id = ?2",
            params![now_ms, project_id],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET sidecar_synced_digest = NULL,
                 delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                 updated_at_ms = ?1
             WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
            params![now_ms, project_id],
        )?;
        validate_project_context_budget_in_tx(&tx, project_id)?;
        tx.commit()?;

        let list = self.list_project_credential_guides(project_id, true)?;
        list.into_iter()
            .find(|g| g.alias == alias)
            .ok_or_else(|| StoreError::NotFound(format!("credential guide '{alias}'")))
    }

    /// Revokes a project credential usage guide card by `guide_id`, bumping `guides_revision`.
    pub fn revoke_project_credential_guide(
        &mut self,
        guide_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let project_id: Option<String> = self
            .conn
            .query_row(
                "SELECT project_id FROM project_credential_guides WHERE guide_id = ?1",
                params![guide_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(project_id) = project_id else {
            return Ok(false);
        };
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE project_credential_guides
             SET revoked_at_ms = ?1, updated_at_ms = ?1
             WHERE guide_id = ?2 AND revoked_at_ms IS NULL",
            params![now_ms, guide_id],
        )?;
        if changed > 0 {
            ensure_project_context_profile_in_tx(&tx, &project_id, now_ms)?;
            tx.execute(
                "UPDATE project_context_profiles
                 SET guides_revision = guides_revision + 1,
                     updated_at_ms = ?1
                 WHERE project_id = ?2",
                params![now_ms, project_id],
            )?;
            tx.execute(
                "UPDATE thread_context_states
                 SET sidecar_synced_digest = NULL,
                     delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                     updated_at_ms = ?1
                 WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                params![now_ms, project_id],
            )?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Lists credential usage guide cards for `project_id`.
    pub fn list_project_credential_guides(
        &self,
        project_id: &str,
        include_revoked: bool,
    ) -> Result<Vec<CredentialGuideSummary>, StoreError> {
        list_project_credential_guides_in_conn(&self.conn, project_id, include_revoked)
    }

    /// Computes the live [`EffectiveContextSet`] for `thread_id` directly from SQLite (`T-18`).
    ///
    /// Includes active project + thread facts, unconfirmed revoked fact notices, live metadata-only
    /// credential guides, project convention deltas (when changed since frozen prefix), and
    /// `project_deleted_notice`.
    pub fn compute_effective_context_set_for_thread(
        &self,
        thread_id: &str,
        worktree_forbid_delta: Vec<String>,
    ) -> Result<EffectiveContextSet, StoreError> {
        compute_effective_context_set_in_conn(&self.conn, thread_id, worktree_forbid_delta)
    }

    /// Computes a project-scoped [`EffectiveContextSet`] for pre-persistence budget preflight when
    /// creating a brand-new thread (`thread_id == None`, `WO-160`, P2-2).
    pub fn compute_project_preflight_context_set(
        &self,
        project_id: &str,
    ) -> Result<EffectiveContextSet, StoreError> {
        compute_project_preflight_context_set_in_conn(&self.conn, project_id)
    }

    /// Reads [`GlobalDelegationRoutes`] from `app_preferences`, falling back safely to defaults
    /// if missing or corrupted.
    pub fn get_global_delegation_routes(&self) -> Result<GlobalDelegationRoutes, StoreError> {
        let raw = self.get_preference(PREF_DELEGATION_ROUTES_JSON)?;
        Ok(raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<GlobalDelegationRoutes>(s).ok())
            .unwrap_or_default())
    }

    /// Persists [`GlobalDelegationRoutes`] to `app_preferences`.
    pub fn set_global_delegation_routes(
        &mut self,
        routes: &GlobalDelegationRoutes,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let encoded = serde_json::to_string(routes)?;
        self.set_preference(PREF_DELEGATION_ROUTES_JSON, &encoded, now_ms)
    }

    /// Updates an already-`staged` initial handoff receipt in place when the fact-set digest did
    /// not change between commit and final wire assembly (`WO-160`, P2-4), returning `Ok(Some(_))`
    /// if the receipt was still `staged` and reused, or `Ok(None)` if it had already transitioned.
    #[allow(clippy::too_many_arguments)]
    pub fn update_staged_fact_delivery_receipt_for_send(
        &mut self,
        receipt_id: &str,
        native_session_id: Option<&str>,
        attempt_id: &str,
        connection_generation: Option<i64>,
        payload_sha256: &str,
        payload_bytes: usize,
        now_ms: i64,
    ) -> Result<Option<FactDeliveryReceiptRecord>, StoreError> {
        let changed = self.conn.execute(
            "UPDATE fact_delivery_receipts
             SET native_session_id = COALESCE(?1, native_session_id),
                 attempt_id = ?2,
                 connection_generation = COALESCE(?3, connection_generation),
                 payload_sha256 = ?4,
                 payload_bytes = ?5,
                 updated_at_ms = ?6
             WHERE receipt_id = ?7 AND state = 'staged'",
            params![
                native_session_id,
                attempt_id,
                connection_generation,
                payload_sha256,
                i64::try_from(payload_bytes).unwrap_or(i64::MAX),
                now_ms,
                receipt_id,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        read_fact_receipt_in_conn(&self.conn, receipt_id)
    }

    /// Stages a fact delivery receipt (`state = 'staged'`) prior to external wire dispatch.
    pub fn stage_fact_delivery_receipt(
        &mut self,
        p: &StageFactReceiptParams,
        now_ms: i64,
    ) -> Result<FactDeliveryReceiptRecord, StoreError> {
        let receipt_id = p
            .receipt_id
            .clone()
            .unwrap_or_else(|| next_unique_id("fdr", now_ms));
        let fact_ids_json = serde_json::to_string(&p.fact_ids)?;
        let tx = self.conn.transaction()?;
        ensure_thread_context_state_in_tx(&tx, &p.thread_id, now_ms)?;
        tx.execute(
            "INSERT INTO fact_delivery_receipts (
                receipt_id, thread_id, native_epoch, native_session_id,
                attempt_id, connection_generation, compaction_generation,
                thread_facts_revision, project_facts_revision, project_profile_revision,
                effective_digest, fact_ids_json, payload_sha256, payload_bytes,
                channel, request_ref, native_message_id, state, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7,
                ?8, ?9, ?10,
                ?11, ?12, ?13, ?14,
                ?15, ?16, NULL, 'staged', ?17, ?17
             )",
            params![
                receipt_id,
                p.thread_id,
                p.native_epoch,
                p.native_session_id,
                p.attempt_id,
                p.connection_generation,
                p.compaction_generation,
                p.thread_facts_revision,
                p.project_facts_revision,
                p.project_profile_revision,
                p.effective_digest,
                fact_ids_json,
                p.payload_sha256,
                i64::try_from(p.payload_bytes).unwrap_or(i64::MAX),
                p.channel,
                p.request_ref,
                now_ms,
            ],
        )?;
        tx.commit()?;
        self.get_fact_delivery_receipt(&receipt_id)?
            .ok_or_else(|| StoreError::NotFound(format!("fact delivery receipt '{receipt_id}'")))
    }

    /// Write-before-wire barrier (`R3-P1-03`): atomically promotes `staged -> dispatched` right
    /// before writing the external engine frame.
    pub fn mark_fact_delivery_receipt_dispatched(
        &mut self,
        receipt_id: &str,
        native_session_id: Option<&str>,
        connection_generation: Option<i64>,
        request_ref: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE fact_delivery_receipts
             SET state = 'dispatched',
                 native_session_id = COALESCE(?1, native_session_id),
                 connection_generation = COALESCE(?2, connection_generation),
                 request_ref = COALESCE(?3, request_ref),
                 updated_at_ms = ?4
             WHERE receipt_id = ?5 AND state = 'staged'",
            params![
                native_session_id,
                connection_generation,
                request_ref,
                now_ms,
                receipt_id,
            ],
        )?;
        Ok(rows == 1)
    }

    /// Strict write-before-wire barrier (`WO-160` P1-01): atomically promotes
    /// `staged -> dispatched` ONLY when both `receipt_id` and `expected_attempt_id` match and
    /// `state == 'staged'`, returning `Ok(true)` strictly when exactly 1 row was updated.
    pub fn mark_fact_delivery_receipt_dispatched_for_attempt(
        &mut self,
        receipt_id: &str,
        expected_attempt_id: &str,
        native_session_id: Option<&str>,
        connection_generation: Option<i64>,
        request_ref: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE fact_delivery_receipts
             SET state = 'dispatched',
                 native_session_id = COALESCE(?1, native_session_id),
                 connection_generation = COALESCE(?2, connection_generation),
                 request_ref = COALESCE(?3, request_ref),
                 updated_at_ms = ?4
             WHERE receipt_id = ?5 AND attempt_id = ?6 AND state = 'staged'",
            params![
                native_session_id,
                connection_generation,
                request_ref,
                now_ms,
                receipt_id,
                expected_attempt_id,
            ],
        )?;
        Ok(rows == 1)
    }

    /// Binds `request_ref` (e.g. Agy `<client_instance_id>:<request_id>` or Codex `turn_id`)
    /// onto an active `staged`/`dispatched` receipt for post-crash readback correlation (`P1-02`).
    pub fn bind_fact_receipt_request_ref(
        &mut self,
        receipt_id: &str,
        request_ref: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE fact_delivery_receipts
             SET request_ref = ?1,
                 updated_at_ms = ?2
             WHERE receipt_id = ?3 AND state IN ('staged', 'dispatched')",
            params![request_ref, now_ms, receipt_id],
        )?;
        Ok(rows == 1)
    }

    /// Backfills `native_session_id` onto an in-flight `staged`/`dispatched` receipt once the
    /// first native session binding returns.
    pub fn bind_fact_receipt_native_session_id(
        &mut self,
        receipt_id: &str,
        native_session_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE fact_delivery_receipts
             SET native_session_id = ?1,
                 updated_at_ms = ?2
             WHERE receipt_id = ?3 AND state IN ('staged', 'dispatched')",
            params![native_session_id, now_ms, receipt_id],
        )?;
        Ok(rows > 0)
    }

    /// Two-phase strict conditional receipt confirmation inside an `IMMEDIATE` transaction (`R3-P1-01`).
    ///
    /// - Phase 1 (identity & in-flight gate): `state == 'dispatched'`, `thread_id`, `attempt_id`,
    ///   and `connection_generation` (when recorded) MUST match; otherwise silently returns
    ///   `ReceiptConfirmOutcome::Ignored` with ZERO writes (never overwrites terminal/unknown states!).
    /// - Phase 2 (epoch & effective set freshness): compares `native_epoch`, non-empty matching
    ///   `native_session_id`, `compaction_generation`, and the full revision/digest tuple.
    ///   - All match -> `accepted` + updates `thread_context_states.delivered_*` & `delivery_status='synced'`.
    ///   - Any stale -> `accepted_stale` WITHOUT touching `thread_context_states`.
    pub fn confirm_fact_delivery_receipt_two_phase(
        &mut self,
        p: &ConfirmFactReceiptParams,
        now_ms: i64,
    ) -> Result<ReceiptConfirmOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(receipt) = read_fact_receipt_in_conn(&tx, &p.receipt_id)? else {
            tx.commit()?;
            return Ok(ReceiptConfirmOutcome::Ignored);
        };

        // Phase 1: hard identity & in-flight gate.
        if receipt.state != FactReceiptState::Dispatched
            || receipt.thread_id != p.thread_id
            || receipt.attempt_id != p.expected_attempt_id
        {
            tx.commit()?;
            return Ok(ReceiptConfirmOutcome::Ignored);
        }
        if let Some(rec_gen) = receipt.connection_generation
            && p.live_connection_generation != Some(rec_gen)
        {
            tx.commit()?;
            return Ok(ReceiptConfirmOutcome::Ignored);
        }

        let Some(state) = read_thread_context_state_in_conn(&tx, &p.thread_id)? else {
            tx.commit()?;
            return Ok(ReceiptConfirmOutcome::Ignored);
        };

        // Phase 2: epoch, native_session_id, compaction_generation, and effective set freshness.
        let sid_fresh = match (
            state.native_session_id.as_deref().map(str::trim),
            receipt.native_session_id.as_deref().map(str::trim),
        ) {
            (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => a == b,
            _ => false,
        };
        let is_fresh = state.native_epoch == receipt.native_epoch
            && sid_fresh
            && state.compaction_generation == receipt.compaction_generation
            && p.current_effective_set.thread_facts_revision == receipt.thread_facts_revision
            && p.current_effective_set.project_facts_revision == receipt.project_facts_revision
            && p.current_effective_set.project_profile_revision == receipt.project_profile_revision
            && p.current_effective_set.effective_digest == receipt.effective_digest;

        let outcome = if is_fresh {
            let changed = tx.execute(
                "UPDATE fact_delivery_receipts
                 SET state = 'accepted',
                     native_message_id = COALESCE(?1, native_message_id),
                     updated_at_ms = ?2
                 WHERE receipt_id = ?3 AND state = 'dispatched' AND attempt_id = ?4",
                params![
                    p.native_message_id,
                    now_ms,
                    p.receipt_id,
                    p.expected_attempt_id,
                ],
            )?;
            if changed == 0 {
                ReceiptConfirmOutcome::Ignored
            } else {
                let clear_stop_pending = !p.current_effective_set.approval_rule_enabled;
                tx.execute(
                    "UPDATE thread_context_states
                     SET delivered_facts_revision = ?1,
                         delivered_project_facts_revision = ?2,
                         delivered_project_profile_revision = ?3,
                         delivered_effective_digest = ?4,
                         agy_bootstrap_delivered_epoch = CASE WHEN ?5 != 0 THEN ?6 ELSE agy_bootstrap_delivered_epoch END,
                         agy_bootstrap_delivered_generation = CASE WHEN ?5 != 0 THEN ?7 ELSE agy_bootstrap_delivered_generation END,
                         approval_stop_pending = CASE WHEN ?8 != 0 THEN 0 ELSE approval_stop_pending END,
                         delivery_status = 'synced',
                         updated_at_ms = ?9
                     WHERE thread_id = ?10",
                    params![
                        receipt.thread_facts_revision,
                        receipt.project_facts_revision,
                        receipt.project_profile_revision,
                        receipt.effective_digest,
                        if p.agy_bootstrap_included { 1_i64 } else { 0_i64 },
                        receipt.native_epoch,
                        receipt.compaction_generation,
                        if clear_stop_pending { 1_i64 } else { 0_i64 },
                        now_ms,
                        p.thread_id,
                    ],
                )?;
                ReceiptConfirmOutcome::Accepted
            }
        } else {
            let changed = tx.execute(
                "UPDATE fact_delivery_receipts
                 SET state = 'accepted_stale',
                     native_message_id = COALESCE(?1, native_message_id),
                     updated_at_ms = ?2
                 WHERE receipt_id = ?3 AND state = 'dispatched' AND attempt_id = ?4",
                params![
                    p.native_message_id,
                    now_ms,
                    p.receipt_id,
                    p.expected_attempt_id,
                ],
            )?;
            if changed == 0 {
                ReceiptConfirmOutcome::Ignored
            } else {
                ReceiptConfirmOutcome::AcceptedStale
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Marks a `staged` or `dispatched` receipt as `failed` (Category 1 local preflight or Category 2
    /// explicit engine rejection). Never mutates terminal/unknown receipts.
    pub fn mark_fact_delivery_receipt_failed(
        &mut self,
        receipt_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let tid: Option<String> = tx
            .query_row(
                "SELECT thread_id FROM fact_delivery_receipts WHERE receipt_id = ?1 AND state IN ('staged', 'dispatched')",
                params![receipt_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(tid) = tid else {
            tx.commit()?;
            return Ok(false);
        };
        let rows = tx.execute(
            "UPDATE fact_delivery_receipts
             SET state = 'failed', updated_at_ms = ?1
             WHERE receipt_id = ?2 AND state IN ('staged', 'dispatched')",
            params![now_ms, receipt_id],
        )?;
        if rows > 0 {
            tx.execute(
                "UPDATE thread_context_states
                 SET delivery_status = 'pending', updated_at_ms = ?1
                 WHERE thread_id = ?2 AND delivery_status != 'unknown'",
                params![now_ms, tid],
            )?;
        }
        tx.commit()?;
        Ok(rows > 0)
    }

    /// Marks an in-flight `dispatched` receipt as `unknown` (Category 3: possibly accepted,
    /// disconnect/timeout/crash after wire write) and marks `thread_context_states.delivery_status = 'unknown'`.
    pub fn mark_fact_delivery_receipt_unknown(
        &mut self,
        receipt_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let tid: Option<String> = tx
            .query_row(
                "SELECT thread_id FROM fact_delivery_receipts WHERE receipt_id = ?1 AND state = 'dispatched'",
                params![receipt_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(tid) = tid else {
            tx.commit()?;
            return Ok(false);
        };
        let rows = tx.execute(
            "UPDATE fact_delivery_receipts
             SET state = 'unknown', updated_at_ms = ?1
             WHERE receipt_id = ?2 AND state = 'dispatched'",
            params![now_ms, receipt_id],
        )?;
        if rows > 0 {
            tx.execute(
                "UPDATE thread_context_states
                 SET delivery_status = 'unknown', updated_at_ms = ?1
                 WHERE thread_id = ?2",
                params![now_ms, tid],
            )?;
        }
        tx.commit()?;
        Ok(rows > 0)
    }

    /// Marks an older `staged` receipt as `superseded` when context changed before wire write.
    pub fn mark_fact_delivery_receipt_superseded(
        &mut self,
        receipt_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let rows = self.conn.execute(
            "UPDATE fact_delivery_receipts
             SET state = 'superseded', updated_at_ms = ?1
             WHERE receipt_id = ?2 AND state = 'staged'",
            params![now_ms, receipt_id],
        )?;
        Ok(rows > 0)
    }

    /// Reads one fact delivery receipt by ID.
    pub fn get_fact_delivery_receipt(
        &self,
        receipt_id: &str,
    ) -> Result<Option<FactDeliveryReceiptRecord>, StoreError> {
        read_fact_receipt_in_conn(&self.conn, receipt_id)
    }

    /// Lists all persisted receipt IDs ever emitted for `thread_id` (used by `strip_managed_context_envelope`
    /// so user-typed lookalike headers are never mistakenly stripped, `T-25`).
    pub fn list_known_receipt_ids_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<HashSet<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT receipt_id FROM fact_delivery_receipts WHERE thread_id = ?1",
        )?;
        let rows = stmt.query_map(params![thread_id], |row| row.get::<_, String>(0))?;
        let mut set = HashSet::new();
        for r in rows {
            set.insert(r?);
        }
        Ok(set)
    }

    /// Binds a frozen static prefix hash and native session ID onto `thread_context_states`,
    /// optionally setting `agy_billing_provenance` for clean newly started Agy sessions (`WO-160`).
    pub fn bind_thread_frozen_prefix(
        &mut self,
        thread_id: &str,
        prefix_hash: Option<&str>,
        native_session_id: Option<&str>,
        agy_provenance_if_new: Option<AgyBillingProvenance>,
        now_ms: i64,
    ) -> Result<ThreadContextStateRecord, StoreError> {
        let tx = self.conn.transaction()?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        tx.execute(
            "UPDATE thread_context_states
             SET frozen_prefix_hash = COALESCE(?1, frozen_prefix_hash),
                 native_session_id = COALESCE(?2, native_session_id),
                 agy_billing_provenance = COALESCE(?3, agy_billing_provenance),
                 updated_at_ms = ?4
             WHERE thread_id = ?5",
            params![
                prefix_hash,
                native_session_id,
                agy_provenance_if_new.map(AgyBillingProvenance::code),
                now_ms,
                thread_id,
            ],
        )?;
        tx.commit()?;
        read_thread_context_state_in_conn(&self.conn, thread_id)?
            .ok_or_else(|| StoreError::NotFound(format!("thread context state '{thread_id}'")))
    }

    /// Advances `native_epoch` by 1 during a seamless session relay (or invalidated-prefix rotation),
    /// resets `native_session_id = NULL`, clears `frozen_prefix_hash` & `native_prefix_invalidated_reason`,
    /// and optionally persists a pure conversation excerpt (without mutable pinned facts) (`R2-P1-04`).
    pub fn advance_thread_native_epoch_for_relay(
        &mut self,
        thread_id: &str,
        pending_relay_excerpt: Option<&str>,
        now_ms: i64,
    ) -> Result<i64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let current_epoch: i64 = tx.query_row(
            "SELECT native_epoch FROM thread_context_states WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )?;
        let next_epoch = current_epoch.saturating_add(1);
        tx.execute(
            "UPDATE thread_context_states
             SET native_session_id = NULL,
                 native_epoch = ?1,
                 frozen_prefix_hash = NULL,
                 compaction_generation = 0,
                 max_observed_agy_compaction_step = NULL,
                 agy_bootstrap_delivered_epoch = NULL,
                 agy_bootstrap_delivered_generation = NULL,
                 agy_billing_provenance = 'default_agent_clean',
                 sidecar_synced_epoch = NULL,
                 sidecar_synced_native_session_id = NULL,
                 sidecar_synced_digest = NULL,
                 pi_last_leaf_id = NULL,
                 native_prefix_invalidated_reason = NULL,
                 codex_context_tool_sid = NULL,
                 delivery_status = 'pending',
                 pending_relay_excerpt = ?2,
                 pending_relay_epoch = CASE WHEN ?2 IS NOT NULL THEN ?1 ELSE NULL END,
                 updated_at_ms = ?3
             WHERE thread_id = ?4",
            params![next_epoch, pending_relay_excerpt, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(next_epoch)
    }

    /// Atomically persists deferred ACP session binding (`P1-R5-03`): delegates to
    /// [`Self::commit_thread_config_atomically`] in a single SQLite `IMMEDIATE` transaction.
    pub fn commit_deferred_native_session_binding(
        &mut self,
        thread_id: &str,
        new_native_session_id: &str,
        reset_model_family: bool,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.commit_thread_config_atomically(
            AtomicThreadConfigCommit {
                thread_id,
                update_config: false,
                model_id: None,
                thinking_level: None,
                permission_mode: None,
                bind_native_session_id: Some(new_native_session_id),
                reset_model_family,
            },
            now_ms,
        )
    }

    /// Atomically persists any combination of `model_id`, `thinking_level`, `permission_mode`,
    /// cross-family `native_epoch` advance, and `native_session_id` binding inside ONE SQLite
    /// `IMMEDIATE` transaction (`P1-R6-04`), eliminating multi-step writes and best-effort
    /// compensating DB rollbacks.
    pub fn commit_thread_config_atomically(
        &mut self,
        commit: AtomicThreadConfigCommit<'_>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let cap_profile: Option<String> = tx
            .query_row(
                "SELECT capability_profile FROM threads WHERE id = ?1",
                params![commit.thread_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("thread '{}'", commit.thread_id)))?;
        let normalized_mode = commit
            .permission_mode
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::model::AgyModeOption::normalize_mode_id);
        if normalized_mode.is_some()
            && cap_profile
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case("readonly_review"))
            && normalized_mode.as_deref() != Some(crate::model::CODEX_MODE_READ_ONLY_STRICT)
        {
            return Err(StoreError::InvalidInput(
                "只读验收会话已锁定严格只读权限，禁止切换或提权至其他权限模式".into(),
            ));
        }

        if commit.reset_model_family {
            ensure_thread_context_state_in_tx(&tx, commit.thread_id, now_ms)?;
            let current_epoch: i64 = tx.query_row(
                "SELECT native_epoch FROM thread_context_states WHERE thread_id = ?1",
                params![commit.thread_id],
                |row| row.get(0),
            )?;
            let next_epoch = current_epoch.saturating_add(1);
            tx.execute(
                "UPDATE thread_context_states
                 SET native_session_id = NULL,
                     native_epoch = ?1,
                     frozen_prefix_hash = NULL,
                     compaction_generation = 0,
                     max_observed_agy_compaction_step = NULL,
                     agy_bootstrap_delivered_epoch = NULL,
                     agy_bootstrap_delivered_generation = NULL,
                     agy_billing_provenance = 'default_agent_clean',
                     sidecar_synced_epoch = NULL,
                     sidecar_synced_native_session_id = NULL,
                     sidecar_synced_digest = NULL,
                     pi_last_leaf_id = NULL,
                     native_prefix_invalidated_reason = NULL,
                     codex_context_tool_sid = NULL,
                     delivery_status = 'pending',
                     pending_relay_excerpt = NULL,
                     pending_relay_epoch = NULL,
                     updated_at_ms = ?2
                 WHERE thread_id = ?3",
                params![next_epoch, now_ms, commit.thread_id],
            )?;
        }

        if commit.update_config {
            let rows = tx.execute(
                "UPDATE threads
                 SET model_id = ?1,
                     thinking_level = ?2,
                     updated_at_ms = MAX(updated_at_ms, ?3)
                 WHERE id = ?4",
                params![
                    commit.model_id,
                    commit.thinking_level.map(ThinkingLevel::code),
                    now_ms,
                    commit.thread_id,
                ],
            )?;
            if rows == 0 {
                return Err(StoreError::NotFound(format!("thread '{}'", commit.thread_id)));
            }
        }

        if let Some(ref mode) = normalized_mode {
            let rows = tx.execute(
                "UPDATE threads
                 SET permission_mode = ?1,
                     updated_at_ms = MAX(updated_at_ms, ?2)
                 WHERE id = ?3",
                params![mode, now_ms, commit.thread_id],
            )?;
            if rows == 0 {
                return Err(StoreError::NotFound(format!("thread '{}'", commit.thread_id)));
            }
        }

        if let Some(new_native_session_id) = commit.bind_native_session_id {
            let rows = tx.execute(
                "UPDATE threads
                 SET native_session_id = ?1,
                     updated_at_ms = MAX(updated_at_ms, ?2)
                 WHERE id = ?3",
                params![Some(new_native_session_id), now_ms, commit.thread_id],
            )?;
            if rows == 0 {
                return Err(StoreError::NotFound(format!("thread '{}'", commit.thread_id)));
            }
        } else if commit.reset_model_family {
            let rows = tx.execute(
                "UPDATE threads
                 SET native_session_id = NULL,
                     updated_at_ms = MAX(updated_at_ms, ?1)
                 WHERE id = ?2",
                params![now_ms, commit.thread_id],
            )?;
            if rows == 0 {
                return Err(StoreError::NotFound(format!("thread '{}'", commit.thread_id)));
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Clears `pending_relay_excerpt` after the relayed turn has been accepted.
    pub fn clear_pending_relay_excerpt(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE thread_context_states
             SET pending_relay_excerpt = NULL,
                 pending_relay_epoch = NULL,
                 updated_at_ms = ?1
             WHERE thread_id = ?2",
            params![now_ms, thread_id],
        )?;
        Ok(())
    }

    /// Updates `observability_mode` on `thread_context_states` (e.g. `NativeDbStep` vs `OpaqueConservative`).
    pub fn set_thread_observability_mode(
        &mut self,
        thread_id: &str,
        mode: ContextObservabilityMode,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        tx.execute(
            "UPDATE thread_context_states
             SET observability_mode = ?1,
                 delivery_status = CASE WHEN ?1 = 'opaque_conservative' THEN 'conservative_repeat' ELSE delivery_status END,
                 updated_at_ms = ?2
             WHERE thread_id = ?3",
            params![mode.code(), now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Clears `native_prefix_invalidated_reason` once a fresh clean native session has started.
    pub fn clear_thread_native_prefix_invalidation(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE thread_context_states
             SET native_prefix_invalidated_reason = NULL,
                 updated_at_ms = ?1
             WHERE thread_id = ?2",
            params![now_ms, thread_id],
        )?;
        Ok(())
    }

    /// Records the disk-synced Pi sidecar digest/epoch/SID/leaf after Step 2 completes (`R3-P1-02`).
    pub fn record_pi_sidecar_synced(
        &mut self,
        thread_id: &str,
        native_epoch: i64,
        native_session_id: Option<&str>,
        effective_digest: &str,
        leaf_id: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        tx.execute(
            "UPDATE thread_context_states
             SET sidecar_synced_epoch = ?1,
                 sidecar_synced_native_session_id = ?2,
                 sidecar_synced_digest = ?3,
                 pi_last_leaf_id = COALESCE(?4, pi_last_leaf_id),
                 updated_at_ms = ?5
             WHERE thread_id = ?6",
            params![
                native_epoch,
                native_session_id,
                effective_digest,
                leaf_id,
                now_ms,
                thread_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Clears `sidecar_synced_digest = NULL` in SQLite when invalidating a thread's Pi sidecar.
    pub fn invalidate_pi_sidecar_state_in_db(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE thread_context_states
             SET sidecar_synced_digest = NULL,
                 sidecar_synced_native_session_id = NULL,
                 updated_at_ms = ?1
             WHERE thread_id = ?2",
            params![now_ms, thread_id],
        )?;
        Ok(())
    }

    /// Anti-replay bidirectional Codex `contextCompaction` item recorder inside an `IMMEDIATE` tx (`R3-P1-01`).
    ///
    /// 1. Checks `event_key = 'codex:item:'||id OR native_item_id = id OR native_notified_id = id`
    ///    first -> `Duplicate` (prevents double increment when `thread/compacted` arrived first,
    ///    backfilled `native_item_id = A`, and then `item = A` replays!).
    /// 2. Pairs ONLY with earliest unpaired `codex_notified` on the same `(thread_id, native_epoch,
    ///    native_turn_id)` where `native_item_id IS NULL AND (native_notified_id = id OR native_notified_id IS NULL)`
    ///    (NEVER cross-pairs across explicitly different IDs!).
    /// 3. Otherwise inserts a new row and increments `compaction_generation += 1`.
    pub fn record_codex_compaction_item(
        &mut self,
        thread_id: &str,
        item_id: &str,
        turn_id: Option<&str>,
        now_ms: i64,
    ) -> Result<CompactionRecordOutcome, StoreError> {
        let clean_id = item_id.trim();
        if clean_id.is_empty() {
            return Err(StoreError::InvalidInput(
                "codex contextCompaction item_id must not be empty".into(),
            ));
        }
        let clean_turn = turn_id.map(str::trim).filter(|s| !s.is_empty());
        let event_key = format!("codex:item:{clean_id}");

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let (native_epoch, current_gen): (i64, i64) = tx.query_row(
            "SELECT native_epoch, compaction_generation FROM thread_context_states WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        let duplicate: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM thread_compaction_events
                WHERE thread_id = ?1 AND native_epoch = ?2
                  AND (event_key = ?3 OR native_item_id = ?4 OR native_notified_id = ?4)
             )",
            params![thread_id, native_epoch, &event_key, clean_id],
            |row| row.get(0),
        )?;
        if duplicate {
            tx.commit()?;
            return Ok(CompactionRecordOutcome::Duplicate);
        }

        // Try pairing with an unpaired `codex_notified` on the same turn (strict ID compatibility).
        if let Some(tid) = clean_turn {
            let pair_target: Option<(String, i64)> = tx
                .query_row(
                    "SELECT event_key, compaction_generation
                     FROM thread_compaction_events
                     WHERE thread_id = ?1 AND native_epoch = ?2
                       AND native_turn_id = ?3
                       AND source_kind = 'codex_notified'
                       AND paired_dual_source = 0
                       AND native_item_id IS NULL
                       AND (native_notified_id = ?4 OR native_notified_id IS NULL)
                     ORDER BY created_at_ms ASC, event_key ASC
                     LIMIT 1",
                    params![thread_id, native_epoch, tid, clean_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((paired_key, paired_gen)) = pair_target {
                tx.execute(
                    "UPDATE thread_compaction_events
                     SET native_item_id = ?1, paired_dual_source = 1
                     WHERE thread_id = ?2 AND native_epoch = ?3 AND event_key = ?4",
                    params![clean_id, thread_id, native_epoch, paired_key],
                )?;
                tx.commit()?;
                return Ok(CompactionRecordOutcome::PairedNoIncrement {
                    compaction_generation: paired_gen,
                });
            }
        }

        let new_gen = current_gen.saturating_add(1);
        tx.execute(
            "INSERT INTO thread_compaction_events (
                thread_id, native_epoch, event_key, source_kind,
                native_turn_id, native_item_id, native_notified_id,
                paired_dual_source, is_baseline_watermark,
                compaction_generation, created_at_ms
             ) VALUES (?1, ?2, ?3, 'codex_item', ?4, ?5, NULL, 0, 0, ?6, ?7)",
            params![
                thread_id,
                native_epoch,
                &event_key,
                clean_turn,
                clean_id,
                new_gen,
                now_ms,
            ],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET compaction_generation = ?1,
                 delivery_status = 'pending',
                 sidecar_synced_digest = NULL,
                 updated_at_ms = ?2
             WHERE thread_id = ?3",
            params![new_gen, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(CompactionRecordOutcome::Incremented {
            new_generation: new_gen,
        })
    }

    /// Anti-replay bidirectional Codex `thread/compacted` notification recorder (`R3-P1-01`).
    pub fn record_codex_compaction_notified(
        &mut self,
        thread_id: &str,
        turn_id: Option<&str>,
        compaction_id: Option<&str>,
        now_ms: i64,
    ) -> Result<CompactionRecordOutcome, StoreError> {
        let clean_turn = turn_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_cid = compaction_id.map(str::trim).filter(|s| !s.is_empty());

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let (native_epoch, current_gen): (i64, i64) = tx.query_row(
            "SELECT native_epoch, compaction_generation FROM thread_context_states WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        if let Some(cid) = clean_cid {
            let event_key = format!("codex:notified:{cid}");
            let duplicate: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM thread_compaction_events
                    WHERE thread_id = ?1 AND native_epoch = ?2
                      AND (event_key = ?3 OR native_notified_id = ?4 OR native_item_id = ?4)
                 )",
                params![thread_id, native_epoch, &event_key, cid],
                |row| row.get(0),
            )?;
            if duplicate {
                // If an unpaired codex_item with exact `native_item_id = cid` exists, mark it paired
                // without incrementing!
                let paired: Option<i64> = tx
                    .query_row(
                        "SELECT compaction_generation FROM thread_compaction_events
                         WHERE thread_id = ?1 AND native_epoch = ?2
                           AND source_kind = 'codex_item'
                           AND native_item_id = ?3
                           AND paired_dual_source = 0
                         LIMIT 1",
                        params![thread_id, native_epoch, cid],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(paired_gen) = paired {
                    tx.execute(
                        "UPDATE thread_compaction_events
                         SET native_notified_id = ?1, paired_dual_source = 1
                         WHERE thread_id = ?2 AND native_epoch = ?3 AND native_item_id = ?1",
                        params![cid, thread_id, native_epoch],
                    )?;
                    tx.commit()?;
                    return Ok(CompactionRecordOutcome::PairedNoIncrement {
                        compaction_generation: paired_gen,
                    });
                }
                tx.commit()?;
                return Ok(CompactionRecordOutcome::Duplicate);
            }

            // No duplicate and no matching `codex_item` with `native_item_id == cid`:
            // NEVER cross-pair with a different item_id! Record independently and increment.
            let new_gen = current_gen.saturating_add(1);
            tx.execute(
                "INSERT INTO thread_compaction_events (
                    thread_id, native_epoch, event_key, source_kind,
                    native_turn_id, native_item_id, native_notified_id,
                    paired_dual_source, is_baseline_watermark,
                    compaction_generation, created_at_ms
                 ) VALUES (?1, ?2, ?3, 'codex_notified', ?4, NULL, ?5, 0, 0, ?6, ?7)",
                params![
                    thread_id,
                    native_epoch,
                    &event_key,
                    clean_turn,
                    cid,
                    new_gen,
                    now_ms,
                ],
            )?;
            tx.execute(
                "UPDATE thread_context_states
                 SET compaction_generation = ?1,
                     delivery_status = 'pending',
                     sidecar_synced_digest = NULL,
                     updated_at_ms = ?2
                 WHERE thread_id = ?3",
                params![new_gen, now_ms, thread_id],
            )?;
            tx.commit()?;
            return Ok(CompactionRecordOutcome::Incremented {
                new_generation: new_gen,
            });
        }

        // `compaction_id == None`: pair ONLY with earliest unpaired `codex_item` on the same
        // non-empty `turn_id` whose `native_notified_id IS NULL`.
        if let Some(tid) = clean_turn {
            let pair_target: Option<(String, i64)> = tx
                .query_row(
                    "SELECT event_key, compaction_generation
                     FROM thread_compaction_events
                     WHERE thread_id = ?1 AND native_epoch = ?2
                       AND native_turn_id = ?3
                       AND source_kind = 'codex_item'
                       AND paired_dual_source = 0
                       AND native_notified_id IS NULL
                     ORDER BY created_at_ms ASC, event_key ASC
                     LIMIT 1",
                    params![thread_id, native_epoch, tid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((paired_key, paired_gen)) = pair_target {
                tx.execute(
                    "UPDATE thread_compaction_events
                     SET paired_dual_source = 1
                     WHERE thread_id = ?1 AND native_epoch = ?2 AND event_key = ?3",
                    params![thread_id, native_epoch, paired_key],
                )?;
                tx.commit()?;
                return Ok(CompactionRecordOutcome::PairedNoIncrement {
                    compaction_generation: paired_gen,
                });
            }
        }

        let seq = super::ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let event_key = format!(
            "codex:notified:{}:{seq}",
            clean_turn.unwrap_or("unattributed")
        );
        let new_gen = current_gen.saturating_add(1);
        tx.execute(
            "INSERT INTO thread_compaction_events (
                thread_id, native_epoch, event_key, source_kind,
                native_turn_id, native_item_id, native_notified_id,
                paired_dual_source, is_baseline_watermark,
                compaction_generation, created_at_ms
             ) VALUES (?1, ?2, ?3, 'codex_notified', ?4, NULL, NULL, 0, 0, ?5, ?6)",
            params![
                thread_id,
                native_epoch,
                &event_key,
                clean_turn,
                new_gen,
                now_ms,
            ],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET compaction_generation = ?1,
                 delivery_status = 'pending',
                 sidecar_synced_digest = NULL,
                 updated_at_ms = ?2
             WHERE thread_id = ?3",
            params![new_gen, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(CompactionRecordOutcome::Incremented {
            new_generation: new_gen,
        })
    }

    /// Reconciles ALL active-branch Pi compaction entries in root->leaf order (`R3-P1-01`).
    ///
    /// Catches up every unseen `pi:entry:<id>` even when multiple compaction events queued up;
    /// on initial attach/import with no delivery baseline, records them as `is_baseline_watermark=1`
    /// without spuriously bumping `compaction_generation`.
    pub fn reconcile_pi_active_branch_compactions(
        &mut self,
        thread_id: &str,
        active_compaction_entry_ids_root_to_leaf: &[String],
        leaf_id: Option<&str>,
        is_initial_attach_without_baseline: bool,
        now_ms: i64,
    ) -> Result<PiCompactionReconcileOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let (native_epoch, mut current_gen): (i64, i64) = tx.query_row(
            "SELECT native_epoch, compaction_generation FROM thread_context_states WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;

        let mut baseline_watermarked = 0usize;
        let mut newly_incremented = 0usize;

        for raw_id in active_compaction_entry_ids_root_to_leaf {
            let entry_id = raw_id.trim();
            if entry_id.is_empty() {
                continue;
            }
            let event_key = format!("pi:entry:{entry_id}");
            let exists: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM thread_compaction_events
                    WHERE thread_id = ?1 AND native_epoch = ?2 AND event_key = ?3
                 )",
                params![thread_id, native_epoch, &event_key],
                |row| row.get(0),
            )?;
            if exists {
                continue;
            }
            if is_initial_attach_without_baseline {
                tx.execute(
                    "INSERT INTO thread_compaction_events (
                        thread_id, native_epoch, event_key, source_kind,
                        paired_dual_source, is_baseline_watermark,
                        compaction_generation, created_at_ms
                     ) VALUES (?1, ?2, ?3, 'pi_entry', 0, 1, ?4, ?5)",
                    params![thread_id, native_epoch, &event_key, current_gen, now_ms],
                )?;
                baseline_watermarked += 1;
            } else {
                current_gen = current_gen.saturating_add(1);
                tx.execute(
                    "INSERT INTO thread_compaction_events (
                        thread_id, native_epoch, event_key, source_kind,
                        paired_dual_source, is_baseline_watermark,
                        compaction_generation, created_at_ms
                     ) VALUES (?1, ?2, ?3, 'pi_entry', 0, 0, ?4, ?5)",
                    params![thread_id, native_epoch, &event_key, current_gen, now_ms],
                )?;
                newly_incremented += 1;
            }
        }

        if newly_incremented > 0 {
            tx.execute(
                "UPDATE thread_context_states
                 SET compaction_generation = ?1,
                     pi_last_leaf_id = COALESCE(?2, pi_last_leaf_id),
                     delivery_status = 'pending',
                     sidecar_synced_digest = NULL,
                     updated_at_ms = ?3
                 WHERE thread_id = ?4",
                params![current_gen, leaf_id, now_ms, thread_id],
            )?;
        } else if let Some(lid) = leaf_id {
            tx.execute(
                "UPDATE thread_context_states
                 SET pi_last_leaf_id = ?1, updated_at_ms = ?2
                 WHERE thread_id = ?3",
                params![lid, now_ms, thread_id],
            )?;
        }

        tx.commit()?;
        Ok(PiCompactionReconcileOutcome {
            baseline_watermarked,
            newly_incremented,
            compaction_generation: current_gen,
        })
    }

    /// Records a manual Agy `/compact` completion isolated by `client_instance_id` and
    /// bidirectionally deduplicated against read-only Agy DB step watermarks (`R2-P1-03`, `T-19`).
    #[allow(clippy::too_many_arguments)]
    pub fn record_agy_manual_compaction(
        &mut self,
        thread_id: &str,
        client_instance_id: &str,
        prompt_req_id: i64,
        pre_step: Option<i64>,
        observed_post_step: Option<i64>,
        window_start_ms: i64,
        window_end_ms: i64,
        now_ms: i64,
    ) -> Result<CompactionRecordOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let (native_epoch, current_gen, max_step): (i64, i64, Option<i64>) = tx.query_row(
            "SELECT native_epoch, compaction_generation, max_observed_agy_compaction_step
             FROM thread_context_states WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        let manual_key = format!("agy:manual:{client_instance_id}:{prompt_req_id}");
        let dup_manual: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM thread_compaction_events
                WHERE thread_id = ?1 AND native_epoch = ?2 AND event_key = ?3
             )",
            params![thread_id, native_epoch, &manual_key],
            |row| row.get(0),
        )?;
        if dup_manual {
            tx.commit()?;
            return Ok(CompactionRecordOutcome::Duplicate);
        }

        // If a brand-new DB step S > pre_step was observed immediately:
        if let Some(post_s) = observed_post_step
            && pre_step.is_none_or(|pre| post_s > pre)
        {
            let step_key = format!("agy:step:{post_s}");
            let existing_step_gen: Option<i64> = tx
                .query_row(
                    "SELECT compaction_generation FROM thread_compaction_events
                     WHERE thread_id = ?1 AND native_epoch = ?2 AND (event_key = ?3 OR native_step_index = ?4)
                     LIMIT 1",
                    params![thread_id, native_epoch, &step_key, post_s],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(g) = existing_step_gen {
                // Concurrent DB probe already recorded `agy:step:<post_s>`: pair without double-incrementing.
                tx.execute(
                    "UPDATE thread_compaction_events
                     SET paired_dual_source = 1,
                         window_start_ms = COALESCE(window_start_ms, ?1),
                         window_end_ms = COALESCE(window_end_ms, ?2)
                     WHERE thread_id = ?3 AND native_epoch = ?4 AND (event_key = ?5 OR native_step_index = ?6)",
                    params![
                        window_start_ms,
                        window_end_ms,
                        thread_id,
                        native_epoch,
                        &step_key,
                        post_s,
                    ],
                )?;
                tx.commit()?;
                return Ok(CompactionRecordOutcome::PairedNoIncrement {
                    compaction_generation: g,
                });
            }
            let new_gen = current_gen.saturating_add(1);
            let next_max_step = max_step.map_or(post_s, |m| m.max(post_s));
            tx.execute(
                "INSERT INTO thread_compaction_events (
                    thread_id, native_epoch, event_key, source_kind,
                    paired_dual_source, is_baseline_watermark,
                    native_step_index, window_start_ms, window_end_ms,
                    compaction_generation, created_at_ms
                 ) VALUES (?1, ?2, ?3, 'agy_db_step', 1, 0, ?4, ?5, ?6, ?7, ?8)",
                params![
                    thread_id,
                    native_epoch,
                    &step_key,
                    post_s,
                    window_start_ms,
                    window_end_ms,
                    new_gen,
                    now_ms,
                ],
            )?;
            tx.execute(
                "UPDATE thread_context_states
                 SET compaction_generation = ?1,
                     max_observed_agy_compaction_step = ?2,
                     observability_mode = 'native_db_step',
                     delivery_status = 'pending',
                     updated_at_ms = ?3
                 WHERE thread_id = ?4",
                params![new_gen, next_max_step, now_ms, thread_id],
            )?;
            tx.commit()?;
            return Ok(CompactionRecordOutcome::Incremented {
                new_generation: new_gen,
            });
        }

        // DB step hasn't flushed yet -> record `agy:manual:<instance>:<req>` with window so a
        // delayed DB step scan pairs cleanly without double-incrementing!
        let new_gen = current_gen.saturating_add(1);
        tx.execute(
            "INSERT INTO thread_compaction_events (
                thread_id, native_epoch, event_key, source_kind,
                paired_dual_source, is_baseline_watermark,
                native_step_index, window_start_ms, window_end_ms,
                compaction_generation, created_at_ms
             ) VALUES (?1, ?2, ?3, 'agy_manual', 0, 0, NULL, ?4, ?5, ?6, ?7)",
            params![
                thread_id,
                native_epoch,
                &manual_key,
                window_start_ms,
                window_end_ms,
                new_gen,
                now_ms,
            ],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET compaction_generation = ?1,
                 delivery_status = 'pending',
                 updated_at_ms = ?2
             WHERE thread_id = ?3",
            params![new_gen, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(CompactionRecordOutcome::Incremented {
            new_generation: new_gen,
        })
    }

    /// Records a newly observed Agy read-only DB compaction step, pairing with any unpaired
    /// recent `agy_manual` record whose window covers `now_ms` (within ±60s slack) (`T-19`).
    pub fn record_agy_db_compaction_step(
        &mut self,
        thread_id: &str,
        step_index: i64,
        now_ms: i64,
    ) -> Result<CompactionRecordOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let (native_epoch, current_gen, max_step): (i64, i64, Option<i64>) = tx.query_row(
            "SELECT native_epoch, compaction_generation, max_observed_agy_compaction_step
             FROM thread_context_states WHERE thread_id = ?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        if max_step.is_some_and(|m| step_index <= m) {
            tx.commit()?;
            return Ok(CompactionRecordOutcome::Duplicate);
        }
        let step_key = format!("agy:step:{step_index}");
        let dup: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM thread_compaction_events
                WHERE thread_id = ?1 AND native_epoch = ?2
                  AND (event_key = ?3 OR native_step_index = ?4)
             )",
            params![thread_id, native_epoch, &step_key, step_index],
            |row| row.get(0),
        )?;
        if dup {
            tx.commit()?;
            return Ok(CompactionRecordOutcome::Duplicate);
        }

        // Pair with unpaired `agy_manual` record if this delayed step belongs to that manual window.
        let manual_pair: Option<(String, i64)> = tx
            .query_row(
                "SELECT event_key, compaction_generation
                 FROM thread_compaction_events
                 WHERE thread_id = ?1 AND native_epoch = ?2
                   AND source_kind = 'agy_manual'
                   AND paired_dual_source = 0
                   AND native_step_index IS NULL
                   AND (window_end_ms IS NULL OR ?3 <= window_end_ms + 60000)
                 ORDER BY created_at_ms ASC
                 LIMIT 1",
                params![thread_id, native_epoch, now_ms],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((mkey, mgen)) = manual_pair {
            let next_max = max_step.map_or(step_index, |m| m.max(step_index));
            tx.execute(
                "UPDATE thread_compaction_events
                 SET native_step_index = ?1, paired_dual_source = 1
                 WHERE thread_id = ?2 AND native_epoch = ?3 AND event_key = ?4",
                params![step_index, thread_id, native_epoch, mkey],
            )?;
            tx.execute(
                "UPDATE thread_context_states
                 SET max_observed_agy_compaction_step = ?1,
                     observability_mode = 'native_db_step',
                     updated_at_ms = ?2
                 WHERE thread_id = ?3",
                params![next_max, now_ms, thread_id],
            )?;
            tx.commit()?;
            return Ok(CompactionRecordOutcome::PairedNoIncrement {
                compaction_generation: mgen,
            });
        }

        let new_gen = current_gen.saturating_add(1);
        let next_max = max_step.map_or(step_index, |m| m.max(step_index));
        tx.execute(
            "INSERT INTO thread_compaction_events (
                thread_id, native_epoch, event_key, source_kind,
                paired_dual_source, is_baseline_watermark,
                native_step_index, compaction_generation, created_at_ms
             ) VALUES (?1, ?2, ?3, 'agy_db_step', 0, 0, ?4, ?5, ?6)",
            params![thread_id, native_epoch, &step_key, step_index, new_gen, now_ms],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET compaction_generation = ?1,
                 max_observed_agy_compaction_step = ?2,
                 observability_mode = 'native_db_step',
                 delivery_status = 'pending',
                 updated_at_ms = ?3
             WHERE thread_id = ?4",
            params![new_gen, next_max, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(CompactionRecordOutcome::Incremented {
            new_generation: new_gen,
        })
    }

    /// Inherits active thread pinned facts up to `cutoff_seq` (plus `capability_profile`) onto a
    /// newly forked branch, respecting latest revocations and starting with fresh pending receipts
    /// (`T-12`).
    pub fn inherit_pinned_facts_for_fork(
        &mut self,
        source_thread_id: &str,
        target_thread_id: &str,
        cutoff_seq: i64,
        is_native_agy_fork_from_legacy: bool,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let copied = inherit_pinned_facts_for_fork_in_tx(
            &tx,
            source_thread_id,
            target_thread_id,
            cutoff_seq,
            is_native_agy_fork_from_legacy,
            now_ms,
        )?;
        tx.commit()?;
        Ok(copied)
    }

    /// Startup recovery barrier (`R4-P1-02`): atomically promotes any `dispatched` receipts left
    /// behind by a crash/power-loss to `unknown` BEFORE Watch / Schedule reconciliation runs,
    /// returning all receipts now in `unknown` state so `CoreRuntime` can keep them under native
    /// readback reconciliation instead of falsely settling them as `Failed`/`Interrupted`.
    pub fn promote_dispatched_receipts_to_unknown_on_startup(
        &mut self,
        now_ms: i64,
    ) -> Result<Vec<FactDeliveryReceiptRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE fact_delivery_receipts
             SET state = 'unknown', updated_at_ms = ?1
             WHERE state = 'dispatched'",
            params![now_ms],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET delivery_status = 'unknown', updated_at_ms = ?1
             WHERE thread_id IN (
                 SELECT DISTINCT thread_id FROM fact_delivery_receipts WHERE state = 'unknown'
             )",
            params![now_ms],
        )?;
        let rows: Vec<FactDeliveryReceiptRecord> = {
            let mut stmt = tx.prepare(
                "SELECT
                    receipt_id, thread_id, native_epoch, native_session_id,
                    attempt_id, connection_generation, compaction_generation,
                    thread_facts_revision, project_facts_revision, project_profile_revision,
                    effective_digest, fact_ids_json, payload_sha256, payload_bytes,
                    channel, request_ref, native_message_id, state, created_at_ms, updated_at_ms
                 FROM fact_delivery_receipts
                 WHERE state = 'unknown'
                 ORDER BY updated_at_ms DESC",
            )?;
            let mapped = stmt.query_map([], |row| {
                let fact_ids_json: String = row.get(11)?;
                let fact_ids: Vec<String> =
                    serde_json::from_str(&fact_ids_json).unwrap_or_default();
                let state_raw: String = row.get(17)?;
                Ok(FactDeliveryReceiptRecord {
                    receipt_id: row.get(0)?,
                    thread_id: row.get(1)?,
                    native_epoch: row.get(2)?,
                    native_session_id: row.get(3)?,
                    attempt_id: row.get(4)?,
                    connection_generation: row.get(5)?,
                    compaction_generation: row.get(6)?,
                    thread_facts_revision: row.get(7)?,
                    project_facts_revision: row.get(8)?,
                    project_profile_revision: row.get(9)?,
                    effective_digest: row.get(10)?,
                    fact_ids,
                    payload_sha256: row.get(12)?,
                    payload_bytes: usize::try_from(row.get::<_, i64>(13)?.max(0)).unwrap_or(0),
                    channel: row.get(14)?,
                    request_ref: row.get(15)?,
                    native_message_id: row.get(16)?,
                    state: FactReceiptState::from_code(&state_raw)
                        .unwrap_or(FactReceiptState::Unknown),
                    created_at_ms: row.get(18)?,
                    updated_at_ms: row.get(19)?,
                })
            })?;
            let mut out = Vec::new();
            for r in mapped {
                out.push(r?);
            }
            out
        };
        tx.commit()?;
        Ok(rows)
    }

    /// Reconciles an `unknown` receipt once native readback proves whether the turn was accepted
    /// or never reached the engine (`R3-P1-01`, `WO-164` §2 Gap #3).
    ///
    /// Applies the same epoch, compaction_generation, and effective-context freshness gate as
    /// normal two-phase receipt confirmation so stale reconciled receipts become `accepted_stale`
    /// and NEVER clobber newer facts/revisions in `thread_context_states`.
    pub fn reconcile_unknown_fact_receipt(
        &mut self,
        receipt_id: &str,
        was_accepted: bool,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(receipt) = read_fact_receipt_in_conn(&tx, receipt_id)? else {
            tx.commit()?;
            return Ok(false);
        };
        if receipt.state != FactReceiptState::Unknown {
            tx.commit()?;
            return Ok(false);
        }
        if !was_accepted {
            let changed = tx.execute(
                "UPDATE fact_delivery_receipts
                 SET state = 'failed', updated_at_ms = ?1
                 WHERE receipt_id = ?2 AND state = 'unknown'",
                params![now_ms, receipt_id],
            )?;
            if changed > 0 {
                tx.execute(
                    "UPDATE thread_context_states
                     SET delivery_status = 'pending', updated_at_ms = ?1
                     WHERE thread_id = ?2",
                    params![now_ms, receipt.thread_id],
                )?;
            }
            tx.commit()?;
            return Ok(changed > 0);
        }

        let state = read_thread_context_state_in_conn(&tx, &receipt.thread_id)?;
        let current_eff =
            compute_effective_context_set_in_conn(&tx, &receipt.thread_id, Vec::new()).ok();
        let has_newer_accepted: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM fact_delivery_receipts
                WHERE thread_id = ?1
                  AND receipt_id != ?2
                  AND state = 'accepted'
                  AND (created_at_ms > ?3 OR updated_at_ms > ?4)
             )",
            params![
                &receipt.thread_id,
                &receipt.receipt_id,
                receipt.created_at_ms,
                receipt.updated_at_ms,
            ],
            |row| row.get(0),
        )?;
        let is_fresh = match (state.as_ref(), current_eff.as_ref()) {
            (Some(st), Some(eff)) => {
                let st_sid = st
                    .native_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let rec_sid = receipt
                    .native_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let sid_ok = match (st_sid, rec_sid) {
                    (Some(a), Some(b)) => a == b,
                    (Some(_), None) => false,
                    (None, _) => true,
                };
                let revisions_ok = eff.thread_facts_revision == receipt.thread_facts_revision
                    && eff.project_facts_revision == receipt.project_facts_revision
                    && eff.project_profile_revision == receipt.project_profile_revision;
                let digest_ok = if eff.effective_digest == receipt.effective_digest {
                    true
                } else if st.delivery_status == ContextDeliveryStatus::Unknown
                    && !eff.project_deleted_notice
                    && !eff.approval_stop_notice
                {
                    let mut eff_ids = eff.active_fact_ids();
                    let mut rec_ids = receipt.fact_ids.clone();
                    eff_ids.sort();
                    rec_ids.sort();
                    eff_ids == rec_ids
                } else {
                    false
                };
                !has_newer_accepted
                    && st.native_epoch == receipt.native_epoch
                    && sid_ok
                    && st.compaction_generation == receipt.compaction_generation
                    && revisions_ok
                    && digest_ok
            }
            _ => false,
        };

        let next_state = if is_fresh { "accepted" } else { "accepted_stale" };
        let changed = tx.execute(
            "UPDATE fact_delivery_receipts
             SET state = ?1, updated_at_ms = ?2
             WHERE receipt_id = ?3 AND state = 'unknown'",
            params![next_state, now_ms, receipt_id],
        )?;
        if changed > 0 {
            if is_fresh {
                let clear_stop = current_eff
                    .as_ref()
                    .is_some_and(|e| !e.approval_rule_enabled);
                let rec_sid_non_empty = receipt
                    .native_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                tx.execute(
                    "UPDATE thread_context_states
                     SET native_session_id = COALESCE(native_session_id, ?1),
                         delivered_facts_revision = ?2,
                         delivered_project_facts_revision = ?3,
                         delivered_project_profile_revision = ?4,
                         delivered_effective_digest = ?5,
                         approval_stop_pending = CASE WHEN ?6 != 0 THEN 0 ELSE approval_stop_pending END,
                         delivery_status = 'synced',
                         updated_at_ms = ?7
                     WHERE thread_id = ?8",
                    params![
                        rec_sid_non_empty,
                        receipt.thread_facts_revision,
                        receipt.project_facts_revision,
                        receipt.project_profile_revision,
                        receipt.effective_digest,
                        if clear_stop { 1_i64 } else { 0_i64 },
                        now_ms,
                        receipt.thread_id,
                    ],
                )?;
            } else {
                // Receipt was accepted on the wire, but newer facts/revisions already exist:
                // keep `delivered_*` untouched and mark `delivery_status = 'pending'` so the next
                // turn delivers the fresh authoritative effective set.
                tx.execute(
                    "UPDATE thread_context_states
                     SET delivery_status = CASE WHEN delivery_status = 'unknown' THEN 'pending' ELSE delivery_status END,
                         updated_at_ms = ?1
                     WHERE thread_id = ?2",
                    params![now_ms, receipt.thread_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Returns the set of `thread_id`s currently holding an unreconciled `dispatched`/`unknown` receipt.
    pub fn list_threads_with_in_flight_dispatched_or_unknown_receipts(
        &self,
    ) -> Result<HashSet<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT thread_id FROM fact_delivery_receipts WHERE state IN ('dispatched', 'unknown')",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for r in rows {
            out.insert(r?);
        }
        Ok(out)
    }

    /// Lists the latest unresolved `state = 'unknown'` receipt per thread so startup recovery
    /// can schedule real read-only native reconciliation across Codex / Pi / Agy (`WO-160` P1-03).
    pub fn list_unresolved_unknown_fact_receipts(
        &self,
    ) -> Result<Vec<FactDeliveryReceiptRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT receipt_id, thread_id
             FROM fact_delivery_receipts
             WHERE state = 'unknown'
             ORDER BY updated_at_ms DESC, rowid DESC",
        )?;
        let pairs: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen_threads = HashSet::new();
        let mut out = Vec::new();
        for (receipt_id, thread_id) in pairs {
            if seen_threads.insert(thread_id)
                && let Some(rec) = read_fact_receipt_in_conn(&self.conn, &receipt_id)?
            {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Computes SHA-256 of a brief's canonical title + content + criteria.
    pub fn compute_brief_sha256(
        title: &str,
        content: &str,
        acceptance_criteria: &[String],
    ) -> String {
        let payload = serde_json::json!({
            "title": title.trim(),
            "content": content.trim(),
            "acceptance_criteria": acceptance_criteria,
        });
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        sha256_hex(&bytes)
    }

    /// Creates a scoped task brief (`delegation_briefs`) with secret scanning (`WO-160`).
    #[allow(clippy::too_many_arguments)]
    pub fn create_delegation_brief(
        &mut self,
        workspace_id: &str,
        owner_thread_id: Option<&str>,
        route_kind: &str,
        title: &str,
        content: &str,
        acceptance_criteria: &[String],
        now_ms: i64,
    ) -> Result<DelegationBriefRecord, StoreError> {
        let title_clean = title.trim();
        let content_clean = content.trim();
        if title_clean.is_empty() {
            return Err(StoreError::InvalidInput("任务简报标题不能为空".into()));
        }
        if content_clean.is_empty() {
            return Err(StoreError::InvalidInput("任务简报内容不能为空".into()));
        }
        ensure_no_managed_secret(title_clean, SecretSurface::DelegationBrief)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        ensure_no_managed_secret(content_clean, SecretSurface::DelegationBrief)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        for item in acceptance_criteria {
            ensure_no_managed_secret(item, SecretSurface::DelegationBrief)
                .map_err(|err| StoreError::InvalidInput(err.to_string()))?;
        }
        let brief_id = next_unique_id("brief", now_ms);
        let criteria_json = serde_json::to_string(acceptance_criteria)?;
        let content_sha256 = Self::compute_brief_sha256(title_clean, content_clean, acceptance_criteria);
        let route_clean = if route_kind.trim().eq_ignore_ascii_case("review") {
            "review"
        } else {
            "execute"
        };
        self.conn.execute(
            "INSERT INTO delegation_briefs (
                brief_id, workspace_id, owner_thread_id, bound_delegation_id, child_thread_id,
                route_kind, revision, title, content, acceptance_criteria_json,
                content_sha256, revoked_at_ms, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, NULL, NULL, ?4, 1, ?5, ?6, ?7, ?8, NULL, ?9, ?9)",
            params![
                &brief_id,
                workspace_id,
                owner_thread_id,
                route_clean,
                title_clean,
                content_clean,
                &criteria_json,
                &content_sha256,
                now_ms,
            ],
        )?;
        self.get_delegation_brief(&brief_id)?
            .ok_or_else(|| StoreError::NotFound(format!("delegation brief '{brief_id}'")))
    }

    /// 4-step authorization & unique binding of a scoped brief to a new delegation (`WO-160`).
    ///
    /// Checks:
    /// 1. Brief exists and is NOT revoked (`revoked_at_ms IS NULL`);
    /// 2. `brief.workspace_id == expected_workspace_id` (zero cross-project leak);
    /// 3. `brief.owner_thread_id` is `None` or equals `caller_thread_id`;
    /// 4. `brief.bound_delegation_id` is `None` or already equals `delegation_id` (unique binding).
    pub fn authorize_and_bind_brief_for_delegation(
        &mut self,
        brief_id: &str,
        expected_workspace_id: &str,
        caller_thread_id: &str,
        delegation_id: Option<&str>,
        now_ms: i64,
    ) -> Result<DelegationBriefRecord, (u16, &'static str, String)> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        let brief = read_delegation_brief_in_conn(&tx, brief_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| (404, "brief_not_found", format!("任务简报 '{brief_id}' 不存在")))?;
        if brief.revoked_at_ms.is_some() {
            return Err((403, "brief_revoked", format!("任务简报 '{brief_id}' 已撤销")));
        }
        if brief.workspace_id != expected_workspace_id {
            return Err((
                403,
                "brief_workspace_mismatch",
                "禁止跨项目引用其他工作区的任务简报".to_string(),
            ));
        }
        if let Some(ref owner) = brief.owner_thread_id
            && owner != caller_thread_id
        {
            return Err((
                403,
                "brief_owner_mismatch",
                "仅创建该任务简报的父会话可将其绑定到新委派".to_string(),
            ));
        }
        if let Some(ref existing_del) = brief.bound_delegation_id
            && (delegation_id.is_none() || delegation_id != Some(existing_del.as_str()))
        {
            return Err((
                403,
                "brief_already_bound",
                format!(
                    "任务简报 '{brief_id}' 已唯一绑定到委派 '{existing_del}'，禁止重复绑定"
                ),
            ));
        }
        if let Some(del_id) = delegation_id {
            tx.execute(
                "UPDATE delegation_briefs
                 SET bound_delegation_id = ?1, updated_at_ms = ?2
                 WHERE brief_id = ?3",
                params![del_id, now_ms, brief_id],
            )
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        }
        let updated = read_delegation_brief_in_conn(&tx, brief_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| (404, "brief_not_found", format!("任务简报 '{brief_id}' 不存在")))?;
        tx.commit()
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        Ok(updated)
    }

    /// Attaches the dispatched `child_thread_id` onto an already-bound brief (`WO-160`).
    pub fn attach_brief_child_thread(
        &mut self,
        brief_id: &str,
        delegation_id: &str,
        child_thread_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE delegation_briefs
             SET child_thread_id = ?1,
                 bound_delegation_id = COALESCE(bound_delegation_id, ?2),
                 updated_at_ms = ?3
             WHERE brief_id = ?4",
            params![child_thread_id, delegation_id, now_ms, brief_id],
        )?;
        Ok(())
    }

    /// 4-step read authorization for `brief_read` / `p4d-cli brief --id` (`WO-160`, `T-23`).
    ///
    /// Authorized callers:
    /// - Same workspace AND not revoked AND one of:
    ///   (a) `brief.owner_thread_id == caller_thread_id`,
    ///   (b) `brief.child_thread_id == caller_thread_id`,
    ///   (c) caller is the `review_thread_id` of a `delegation_verifications` row referencing `brief_id`.
    pub fn read_authorized_brief(
        &self,
        brief_id: &str,
        caller_thread_id: &str,
        caller_workspace_id: &str,
    ) -> Result<DelegationBriefRecord, (u16, &'static str, String)> {
        let brief = read_delegation_brief_in_conn(&self.conn, brief_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| (404, "brief_not_found", format!("任务简报 '{brief_id}' 不存在")))?;
        if brief.revoked_at_ms.is_some() {
            return Err((403, "brief_revoked", format!("任务简报 '{brief_id}' 已撤销")));
        }
        if brief.workspace_id != caller_workspace_id {
            return Err((
                403,
                "brief_workspace_mismatch",
                "禁止跨项目读取其他工作区的任务简报".to_string(),
            ));
        }
        let is_owner = brief.owner_thread_id.as_deref() == Some(caller_thread_id);
        let is_child = brief.child_thread_id.as_deref() == Some(caller_thread_id);
        let is_bound_reviewer: bool = if !is_owner && !is_child {
            self.conn
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM delegation_verifications
                        WHERE brief_id = ?1 AND review_thread_id = ?2
                     )",
                    params![brief_id, caller_thread_id],
                    |row| row.get(0),
                )
                .unwrap_or(false)
        } else {
            false
        };
        if !is_owner && !is_child && !is_bound_reviewer {
            return Err((
                403,
                "brief_forbidden",
                "当前会话未绑定到该任务简报（仅创建者、受派子会话或对应验收会话可读）".to_string(),
            ));
        }
        Ok(brief)
    }

    /// Reads one scoped task brief (`delegation_briefs`) by `brief_id`.
    pub fn get_delegation_brief(
        &self,
        brief_id: &str,
    ) -> Result<Option<DelegationBriefRecord>, StoreError> {
        read_delegation_brief_in_conn(&self.conn, brief_id)
    }

    /// Marks a delegation brief as revoked (`revoked_at_ms = now_ms`), immediately blocking all
    /// further reads and bindings (`WO-160`, `T-23`).
    pub fn revoke_delegation_brief(
        &mut self,
        brief_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let updated = self.conn.execute(
            "UPDATE delegation_briefs
             SET revoked_at_ms = COALESCE(revoked_at_ms, ?1), updated_at_ms = ?1
             WHERE brief_id = ?2",
            params![now_ms, brief_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!("delegation brief '{brief_id}'")));
        }
        Ok(())
    }

    // =========================================================================
    // Three-Phase Independent Review Verification Contract (`delegation_verifications`)
    // =========================================================================

    /// Phase 1 (`R3-P1-05`): Creates a `pending` verification baseline anchored to an execution
    /// delegation's exact settled result cursor, item ID, SHA-256, cwd, and start workspace
    /// fingerprint.
    pub fn create_delegation_verification_baseline(
        &mut self,
        p: &CreateVerificationBaselineParams,
        now_ms: i64,
    ) -> Result<DelegationVerificationRecord, StoreError> {
        let verification_id = next_unique_id("ver", now_ms);
        self.conn.execute(
            "INSERT INTO delegation_verifications (
                verification_id, execution_delegation_id, execution_thread_id,
                execution_cwd, execution_worktree_branch,
                execution_result_cursor_seq, execution_result_item_id, execution_result_sha256,
                execution_turn_ref, requirements_revision, brief_id, brief_digest,
                workspace_content_fingerprint,
                review_delegation_id, review_thread_id,
                actual_execution_model, actual_review_model, require_distinct_model,
                verdict_status, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3,
                ?4, ?5,
                ?6, ?7, ?8,
                ?9, ?10, ?11, ?12,
                ?13,
                NULL, NULL,
                ?14, NULL, ?15,
                'pending', ?16, ?16
             )",
            params![
                &verification_id,
                &p.execution_delegation_id,
                &p.execution_thread_id,
                &p.execution_cwd,
                p.execution_worktree_branch.as_deref(),
                p.execution_result_cursor_seq,
                &p.execution_result_item_id,
                &p.execution_result_sha256,
                p.execution_turn_ref.as_deref(),
                p.requirements_revision,
                p.brief_id.as_deref(),
                p.brief_digest.as_deref(),
                &p.workspace_content_fingerprint,
                p.actual_execution_model.as_deref(),
                if p.require_distinct_model { 1_i64 } else { 0_i64 },
                now_ms,
            ],
        )?;
        self.get_delegation_verification(&verification_id)?
            .ok_or_else(|| StoreError::NotFound(format!("verification '{verification_id}'")))
    }

    /// Binds the review delegation and review child thread onto a `pending` verification row.
    pub fn bind_verification_review_delegation(
        &mut self,
        verification_id: &str,
        review_delegation_id: &str,
        review_thread_id: &str,
        actual_review_model: Option<&str>,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE delegation_verifications
             SET review_delegation_id = ?1,
                 review_thread_id = ?2,
                 actual_review_model = COALESCE(?3, actual_review_model),
                 updated_at_ms = ?4
             WHERE verification_id = ?5",
            params![
                review_delegation_id,
                review_thread_id,
                actual_review_model,
                now_ms,
                verification_id,
            ],
        )?;
        Ok(())
    }

    /// Updates `actual_review_model` on any pending verification owned by `review_thread_id` once
    /// the review Codex session confirms its live model.
    pub fn record_verification_actual_review_model(
        &mut self,
        review_thread_id: &str,
        actual_review_model: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let model = actual_review_model.trim();
        if model.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE delegation_verifications
             SET actual_review_model = ?1, updated_at_ms = ?2
             WHERE review_thread_id = ?3
               AND verdict_status = 'pending'
               AND verdict_finalized_at_ms IS NULL",
            params![model, now_ms, review_thread_id],
        )?;
        Ok(())
    }

    /// Phase 2 (`R3-P1-05`, `R4-P1-04`): Records an in-flight candidate verdict submitted by the
    /// authenticated `review_thread_id` during its active review turn.
    ///
    /// Hard invariants:
    /// - NEVER writes irreversible `verdict_status = 'passed'` or `verdict_finalized_at_ms`!
    /// - Rejects self-approval by `execution_thread_id` or any unrelated thread (403).
    /// - Rejects if already finalized (409), candidate already frozen (409), or tripwire fired (409).
    pub fn submit_review_candidate_verdict(
        &mut self,
        p: &SubmitCandidateVerdictParams,
        now_ms: i64,
    ) -> Result<DelegationVerificationRecord, (u16, &'static str, String)> {
        let status_norm = p.status.trim().to_ascii_lowercase();
        if status_norm != "passed" && status_norm != "failed" {
            return Err((
                400,
                "invalid_verdict_status",
                "候选裁决 status 仅允许 'passed' 或 'failed'".to_string(),
            ));
        }
        let summary_clean = p.summary.trim();
        if summary_clean.is_empty() {
            return Err((
                400,
                "empty_verdict_summary",
                "候选裁决 summary 不能为空".to_string(),
            ));
        }
        ensure_no_managed_secret(summary_clean, SecretSurface::DelegationBrief)
            .map_err(|err| (400, "secret_blocked", err.to_string()))?;
        if let Some(ref ev) = p.evidence_json {
            ensure_no_managed_secret(ev, SecretSurface::DelegationBrief)
                .map_err(|err| (400, "secret_blocked", err.to_string()))?;
        }

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        let existing = read_delegation_verification_in_conn(&tx, &p.verification_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| {
                (
                    404,
                    "verification_not_found",
                    format!("验收记录 '{}' 不存在", p.verification_id),
                )
            })?;

        if existing.verdict_finalized_at_ms.is_some() || existing.verdict_status != "pending" {
            return Err((
                409,
                "verdict_already_finalized",
                format!(
                    "验收记录 '{}' 已不可逆终裁为 '{}'，禁止覆盖",
                    existing.verification_id, existing.verdict_status
                ),
            ));
        }
        if existing.tripwire_reason.is_some() {
            return Err((
                409,
                "review_tripwire_triggered",
                "验收回合已触发隔离熔断，禁止提交候选裁决".to_string(),
            ));
        }
        if existing.candidate_frozen_at_ms.is_some() {
            return Err((
                409,
                "candidate_already_frozen",
                "验收回合已结束并冻结候选裁决，禁止在终裁阶段迟到修改".to_string(),
            ));
        }
        if existing.execution_thread_id == p.caller_thread_id {
            return Err((
                403,
                "self_approval_forbidden",
                "执行会话禁止自我验收批准".to_string(),
            ));
        }
        if existing.review_thread_id.as_deref() != Some(p.caller_thread_id.as_str()) {
            return Err((
                403,
                "review_caller_mismatch",
                "仅绑定的独立只读验收会话可提交候选裁决".to_string(),
            ));
        }

        let submitted_by = format!("review_thread:{}", p.caller_thread_id);
        tx.execute(
            "UPDATE delegation_verifications
             SET candidate_verdict_status = ?1,
                 candidate_verdict_summary = ?2,
                 candidate_verdict_evidence_json = ?3,
                 candidate_submitted_by = ?4,
                 candidate_submitted_at_ms = ?5,
                 candidate_review_turn_id = ?6,
                 candidate_review_connection_gen = ?7,
                 updated_at_ms = ?5
             WHERE verification_id = ?8
               AND verdict_status = 'pending'
               AND verdict_finalized_at_ms IS NULL
               AND candidate_frozen_at_ms IS NULL
               AND tripwire_reason IS NULL",
            params![
                &status_norm,
                summary_clean,
                p.evidence_json.as_deref(),
                &submitted_by,
                now_ms,
                p.review_turn_id.as_deref(),
                p.review_connection_gen,
                &p.verification_id,
            ],
        )
        .map_err(|e| (500, "storage_error", e.to_string()))?;
        let updated = read_delegation_verification_in_conn(&tx, &p.verification_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| (404, "verification_not_found", "verification missing".into()))?;
        tx.commit()
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        Ok(updated)
    }

    /// R4-P1-04 freeze point on clean review `TurnCompleted`:
    /// - If a candidate was submitted during this review turn, atomically stamps
    ///   `candidate_frozen_at_ms = now_ms` (blocking any late post-turn overwrites while the
    ///   background `end_fingerprint` runs) and returns `Ok(Some(rec))` (still `pending`, ready for
    ///   Phase 3 `end_fingerprint`).
    /// - If NO candidate was submitted (or turn/conn_gen mismatched), IMMEDIATELY finalizes the
    ///   verification as irreversible `unchecked` so it never hangs in `pending`!
    pub fn freeze_review_candidate_at_turn_end(
        &mut self,
        review_thread_id: &str,
        turn_id: Option<&str>,
        connection_gen: Option<i64>,
        now_ms: i64,
    ) -> Result<Option<DelegationVerificationRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(rec) = find_pending_verification_for_review_thread_in_conn(&tx, review_thread_id)?
        else {
            tx.commit()?;
            return Ok(None);
        };
        let has_matching_candidate = rec.candidate_verdict_status.is_some()
            && rec.tripwire_reason.is_none()
            && (rec.candidate_review_turn_id.is_none()
                || turn_id.is_none()
                || rec.candidate_review_turn_id.as_deref() == turn_id)
            && (rec.candidate_review_connection_gen.is_none()
                || connection_gen.is_none()
                || rec.candidate_review_connection_gen == connection_gen);

        if has_matching_candidate {
            tx.execute(
                "UPDATE delegation_verifications
                 SET candidate_frozen_at_ms = COALESCE(candidate_frozen_at_ms, ?1),
                     updated_at_ms = ?1
                 WHERE verification_id = ?2
                   AND verdict_status = 'pending'
                   AND verdict_finalized_at_ms IS NULL",
                params![now_ms, &rec.verification_id],
            )?;
        } else {
            let reason = if rec.tripwire_reason.is_some() {
                format!(
                    "验收回合触发隔离熔断（{}），已终裁为 unchecked",
                    rec.tripwire_reason.as_deref().unwrap_or("tripwire")
                )
            } else {
                "验收回合正常结束但未提交有效候选裁决，已终裁为 unchecked".to_string()
            };
            tx.execute(
                "UPDATE delegation_verifications
                 SET verdict_status = 'unchecked',
                     verdict_summary = ?1,
                     verdict_submitted_by = 'system_host',
                     verdict_finalized_at_ms = ?2,
                     updated_at_ms = ?2
                 WHERE verification_id = ?3
                   AND verdict_status = 'pending'
                   AND verdict_finalized_at_ms IS NULL",
                params![&reason, now_ms, &rec.verification_id],
            )?;
        }
        let updated = read_delegation_verification_in_conn(&tx, &rec.verification_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Runtime tripwire handler (`R3-P0-01`): records `tripwire_reason` AND immediately finalizes
    /// any pending verification for `review_thread_id` as irreversible `unchecked` (invalidating
    /// any prior Phase 2 candidate `passed`).
    pub fn record_verification_tripwire_and_finalize_unchecked(
        &mut self,
        review_thread_id: &str,
        tripwire_reason: &str,
        now_ms: i64,
    ) -> Result<Option<DelegationVerificationRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(rec) = find_pending_verification_for_review_thread_in_conn(&tx, review_thread_id)?
        else {
            tx.commit()?;
            return Ok(None);
        };
        let summary = format!("只读验收触发隔离熔断（{tripwire_reason}），已强制终裁为 unchecked");
        tx.execute(
            "UPDATE delegation_verifications
             SET tripwire_reason = COALESCE(tripwire_reason, ?1),
                 verdict_status = 'unchecked',
                 verdict_summary = ?2,
                 verdict_submitted_by = 'system_tripwire',
                 verdict_finalized_at_ms = ?3,
                 updated_at_ms = ?3
             WHERE verification_id = ?4
               AND verdict_status = 'pending'
               AND verdict_finalized_at_ms IS NULL",
            params![tripwire_reason, &summary, now_ms, &rec.verification_id],
        )?;
        let updated = read_delegation_verification_in_conn(&tx, &rec.verification_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Finalizes a specific `pending` verification row by `verification_id` as `unchecked` (used
    /// when atomic review child thread creation fails before `review_thread_id` is bound, `P1-09`).
    pub fn finalize_verification_unchecked_by_id(
        &mut self,
        verification_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<Option<DelegationVerificationRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE delegation_verifications
             SET verdict_status = 'unchecked',
                 verdict_summary = ?1,
                 verdict_submitted_by = 'system_host',
                 verdict_finalized_at_ms = ?2,
                 updated_at_ms = ?2
             WHERE verification_id = ?3
               AND verdict_status = 'pending'
               AND verdict_finalized_at_ms IS NULL",
            params![reason, now_ms, verification_id],
        )?;
        let updated = read_delegation_verification_in_conn(&tx, verification_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Finalizes a pending verification for `review_thread_id` as `unchecked` (used when the review
    /// turn errors, cancels, or disconnects before clean completion).
    pub fn finalize_pending_verification_unchecked_for_review_thread(
        &mut self,
        review_thread_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<Option<DelegationVerificationRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(rec) = find_pending_verification_for_review_thread_in_conn(&tx, review_thread_id)?
        else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute(
            "UPDATE delegation_verifications
             SET verdict_status = 'unchecked',
                 verdict_summary = ?1,
                 verdict_submitted_by = 'system_host',
                 verdict_finalized_at_ms = ?2,
                 updated_at_ms = ?2
             WHERE verification_id = ?3
               AND verdict_status = 'pending'
               AND verdict_finalized_at_ms IS NULL",
            params![reason, now_ms, &rec.verification_id],
        )?;
        let updated = read_delegation_verification_in_conn(&tx, &rec.verification_id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// Phase 3 atomic finalization (`R3-P1-05`, `R4-P1-04`): evaluates all 7 contract invariants
    /// inside a single `IMMEDIATE` transaction and transitions `pending -> {passed|failed|stale|unchecked}`
    /// irreversibly (`WHERE verification_id = ? AND verdict_status = 'pending' AND verdict_finalized_at_ms IS NULL`).
    pub fn finalize_verification_with_end_fingerprint(
        &mut self,
        p: &FinalizeVerificationParams,
        now_ms: i64,
    ) -> Result<DelegationVerificationRecord, (u16, &'static str, String)> {
        // Pre-read execution result & later-turn checks outside the write lock (same connection,
        // re-verified inside IMMEDIATE tx).
        let existing_pre = self
            .get_delegation_verification(&p.verification_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| {
                (
                    404,
                    "verification_not_found",
                    format!("验收记录 '{}' 不存在", p.verification_id),
                )
            })?;
        let cursor_result = self
            .read_thread_result_at_cursor(
                &existing_pre.execution_thread_id,
                existing_pre.execution_result_cursor_seq,
                &existing_pre.execution_result_item_id,
            )
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        let has_later_turns = self
            .has_later_execution_turns_or_delegations(
                &existing_pre.execution_thread_id,
                existing_pre.execution_result_cursor_seq,
                &existing_pre.execution_delegation_id,
            )
            .map_err(|e| (500, "storage_error", e.to_string()))?;

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        let rec = read_delegation_verification_in_conn(&tx, &p.verification_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| {
                (
                    404,
                    "verification_not_found",
                    format!("验收记录 '{}' 不存在", p.verification_id),
                )
            })?;

        // Invariant 1: Must still be `pending` and not finalized.
        if rec.verdict_finalized_at_ms.is_some() || rec.verdict_status != "pending" {
            return Err((
                409,
                "verdict_already_finalized",
                format!(
                    "验收记录 '{}' 已不可逆终裁为 '{}'",
                    rec.verification_id, rec.verdict_status
                ),
            ));
        }

        // Gather review delegation `read_only_enforced` + actual models + execution delegation phase +
        // execution thread status + current requirements revision + brief digest inside tx.
        let (ro_enforced, review_actual_model_db): (bool, Option<String>) =
            if let Some(ref rev_del_id) = rec.review_delegation_id {
                tx.query_row(
                    "SELECT read_only_enforced, actual_model_id FROM delegation_requests WHERE id = ?1",
                    params![rev_del_id],
                    |row| Ok((row.get::<_, i64>(0)? != 0, row.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(|e| (500, "storage_error", e.to_string()))?
                .unwrap_or((false, None))
            } else {
                (false, None)
            };

        let (exec_phase, exec_actual_model_db): (String, Option<String>) = tx
            .query_row(
                "SELECT phase, actual_model_id FROM delegation_requests WHERE id = ?1",
                params![&rec.execution_delegation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .unwrap_or_else(|| ("unknown".to_string(), None));

        let exec_thread_status: String = tx
            .query_row(
                "SELECT status_kind FROM threads WHERE id = ?1",
                params![&rec.execution_thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .unwrap_or_else(|| "missing".to_string());

        let current_req_rev: i64 = tx
            .query_row(
                "SELECT thread_facts_revision FROM thread_context_states WHERE thread_id = ?1",
                params![&rec.execution_thread_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .unwrap_or(0);

        let current_brief_state: Option<(String, Option<i64>)> =
            if let Some(ref bid) = rec.brief_id {
                tx.query_row(
                    "SELECT content_sha256, revoked_at_ms FROM delegation_briefs WHERE brief_id = ?1",
                    params![bid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| (500, "storage_error", e.to_string()))?
            } else {
                None
            };

        let expected_submitter = rec
            .review_thread_id
            .as_deref()
            .map(|tid| format!("review_thread:{tid}"));

        let actual_exec_model = rec
            .actual_execution_model
            .clone()
            .or(exec_actual_model_db);
        let actual_rev_model = rec
            .actual_review_model
            .clone()
            .or(review_actual_model_db);

        // Evaluate invariants 2..7 deterministically:
        let (final_status, final_summary): (&'static str, String) = if rec.tripwire_reason.is_some()
        {
            (
                "unchecked",
                format!(
                    "触发只读隔离熔断（{}），终裁 unchecked",
                    rec.tripwire_reason.as_deref().unwrap_or("tripwire")
                ),
            )
        } else if !ro_enforced {
            (
                "unchecked",
                "验收会话未获得可验证的强只读沙箱确认（read_only_enforced=0），终裁 unchecked"
                    .to_string(),
            )
        } else if rec.candidate_verdict_status.is_none()
            || rec.candidate_submitted_by.as_deref() != expected_submitter.as_deref()
            || (p.expected_frozen_turn_id.is_some()
                && rec.candidate_review_turn_id.is_some()
                && rec.candidate_review_turn_id != p.expected_frozen_turn_id)
            || (p.expected_frozen_connection_gen.is_some()
                && rec.candidate_review_connection_gen.is_some()
                && rec.candidate_review_connection_gen != p.expected_frozen_connection_gen)
        {
            (
                "unchecked",
                "缺少由绑定验收会话在当前回合提交的有效候选裁决，终裁 unchecked".to_string(),
            )
        } else if exec_phase != "succeeded"
            || exec_thread_status == "running"
            || has_later_turns
            || cursor_result
                .as_ref()
                .is_none_or(|(_, sha)| sha != &rec.execution_result_sha256)
        {
            (
                "stale",
                "执行委派结果已漂移或被同线程后续执行回合覆盖，验收结果已失效（stale）".to_string(),
            )
        } else if current_req_rev != rec.requirements_revision
            || (rec.brief_id.is_some()
                && current_brief_state.as_ref().is_none_or(|(sha, revoked)| {
                    revoked.is_some() || rec.brief_digest.as_deref() != Some(sha.as_str())
                }))
        {
            (
                "stale",
                "需求固定事实或任务简报在验收期间发生变更/撤销，验收结果已失效（stale）".to_string(),
            )
        } else {
            match &p.end_workspace_fingerprint {
                Err(fp_err) => (
                    "unchecked",
                    format!("结束工作区指纹采集失败（{fp_err}），无法证明验收期间工作区未被修改，终裁 unchecked"),
                ),
                Ok(end_fp) if end_fp != &rec.workspace_content_fingerprint => (
                    "stale",
                    "验收期间工作区内容指纹发生变化（文件被修改或新增），验收结果已失效（stale）"
                        .to_string(),
                ),
                Ok(_) => {
                    let cand = rec
                        .candidate_verdict_status
                        .as_deref()
                        .unwrap_or("unchecked");
                    if cand == "passed" && rec.require_distinct_model {
                        match (actual_exec_model.as_deref(), actual_rev_model.as_deref()) {
                            (Some(em), Some(rm))
                                if !em.trim().is_empty()
                                    && !rm.trim().is_empty()
                                    && !em.trim().eq_ignore_ascii_case(rm.trim()) =>
                            {
                                (
                                    "passed",
                                    rec.candidate_verdict_summary
                                        .clone()
                                        .unwrap_or_else(|| "独立只读验收通过".to_string()),
                                )
                            }
                            (Some(em), Some(rm))
                                if !em.trim().is_empty() && em.trim().eq_ignore_ascii_case(rm.trim()) =>
                            {
                                (
                                    "unchecked",
                                    format!(
                                        "已开启「要求与执行不同模型」，但实际执行模型与验收模型均为 '{em}'，已拒绝通过并终裁 unchecked"
                                    ),
                                )
                            }
                            _ => (
                                "unchecked",
                                "已开启「要求与执行不同模型」，但缺少实际执行/验收模型信息，无法证明模型独立性，终裁 unchecked"
                                    .to_string(),
                            ),
                        }
                    } else if cand == "passed" {
                        (
                            "passed",
                            rec.candidate_verdict_summary
                                .clone()
                                .unwrap_or_else(|| "独立只读验收通过".to_string()),
                        )
                    } else {
                        (
                            "failed",
                            rec.candidate_verdict_summary
                                .clone()
                                .unwrap_or_else(|| "独立只读验收未通过".to_string()),
                        )
                    }
                }
            }
        };

        let final_submitter = rec
            .candidate_submitted_by
            .as_deref()
            .unwrap_or("system_host");
        let changed = tx
            .execute(
                "UPDATE delegation_verifications
                 SET verdict_status = ?1,
                     verdict_summary = ?2,
                     verdict_evidence_json = candidate_verdict_evidence_json,
                     verdict_submitted_by = ?3,
                     verdict_finalized_at_ms = ?4,
                     actual_execution_model = COALESCE(?5, actual_execution_model),
                     actual_review_model = COALESCE(?6, actual_review_model),
                     updated_at_ms = ?4
                 WHERE verification_id = ?7
                   AND verdict_status = 'pending'
                   AND verdict_finalized_at_ms IS NULL",
                params![
                    final_status,
                    &final_summary,
                    final_submitter,
                    now_ms,
                    actual_exec_model.as_deref(),
                    actual_rev_model.as_deref(),
                    &p.verification_id,
                ],
            )
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        if changed == 0 {
            return Err((
                409,
                "verdict_already_finalized",
                format!("验收记录 '{}' 已被并发终裁", p.verification_id),
            ));
        }
        let updated = read_delegation_verification_in_conn(&tx, &p.verification_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| (404, "verification_not_found", "verification missing".into()))?;
        tx.commit()
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        Ok(updated)
    }

    /// Human operator explicit finalization for `Manual` review or direct operator sign-off.
    pub fn finalize_verification_by_human_operator(
        &mut self,
        verification_id: &str,
        status: &str,
        summary: &str,
        evidence_json: Option<&str>,
        now_ms: i64,
    ) -> Result<DelegationVerificationRecord, (u16, &'static str, String)> {
        let st = status.trim().to_ascii_lowercase();
        if st != "passed" && st != "failed" {
            return Err((
                400,
                "invalid_verdict_status",
                "人工终裁 status 仅允许 'passed' 或 'failed'".to_string(),
            ));
        }
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        let changed = tx
            .execute(
                "UPDATE delegation_verifications
                 SET verdict_status = ?1,
                     verdict_summary = ?2,
                     verdict_evidence_json = ?3,
                     verdict_submitted_by = 'human_operator',
                     verdict_finalized_at_ms = ?4,
                     updated_at_ms = ?4
                 WHERE verification_id = ?5
                   AND verdict_status = 'pending'
                   AND verdict_finalized_at_ms IS NULL",
                params![&st, summary.trim(), evidence_json, now_ms, verification_id],
            )
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        if changed == 0 {
            return Err((
                409,
                "verdict_already_finalized",
                format!("验收记录 '{verification_id}' 不存在或已终裁"),
            ));
        }
        let updated = read_delegation_verification_in_conn(&tx, verification_id)
            .map_err(|e| (500, "storage_error", e.to_string()))?
            .ok_or_else(|| (404, "verification_not_found", "verification missing".into()))?;
        tx.commit()
            .map_err(|e| (500, "storage_error", e.to_string()))?;
        Ok(updated)
    }

    /// Reads one `delegation_verifications` row by `verification_id`.
    pub fn get_delegation_verification(
        &self,
        verification_id: &str,
    ) -> Result<Option<DelegationVerificationRecord>, StoreError> {
        read_delegation_verification_in_conn(&self.conn, verification_id)
    }

    /// Finds the active `pending` verification row owned by `review_thread_id`, if any.
    pub fn get_pending_verification_for_review_thread(
        &self,
        review_thread_id: &str,
    ) -> Result<Option<DelegationVerificationRecord>, StoreError> {
        find_pending_verification_for_review_thread_in_conn(&self.conn, review_thread_id)
    }

    /// Lists verification records associated with an `execution_delegation_id`.
    pub fn list_verifications_for_execution_delegation(
        &self,
        execution_delegation_id: &str,
    ) -> Result<Vec<DelegationVerificationRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT
                verification_id, execution_delegation_id, execution_thread_id,
                execution_cwd, execution_worktree_branch,
                execution_result_cursor_seq, execution_result_item_id, execution_result_sha256,
                execution_turn_ref, requirements_revision, brief_id, brief_digest,
                workspace_content_fingerprint, review_delegation_id, review_thread_id,
                actual_execution_model, actual_review_model, require_distinct_model,
                candidate_verdict_status, candidate_verdict_summary, candidate_verdict_evidence_json,
                candidate_submitted_by, candidate_submitted_at_ms,
                candidate_review_turn_id, candidate_review_connection_gen, candidate_frozen_at_ms,
                tripwire_reason, verdict_status, verdict_summary, verdict_evidence_json,
                verdict_submitted_by, verdict_finalized_at_ms, created_at_ms, updated_at_ms
             FROM delegation_verifications
             WHERE execution_delegation_id = ?1
             ORDER BY updated_at_ms DESC",
        )?;
        let rows = stmt.query_map(params![execution_delegation_id], read_verification_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists `(thread_id, harness, native_session_id)` for every thread belonging to `project_id`.
    pub fn list_threads_for_workspace(
        &self,
        project_id: &str,
    ) -> Result<Vec<(String, HarnessKind, Option<String>)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, harness, native_session_id
             FROM threads
             WHERE project_id = ?1",
        )?;
        let rows = stmt.query_map(params![project_id], |row| {
            let id: String = row.get(0)?;
            let harness_raw: String = row.get(1)?;
            let native_sid: Option<String> = row.get(2)?;
            Ok((
                id,
                HarnessKind::from_code(&harness_raw).unwrap_or(HarnessKind::Codex),
                native_sid,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn read_delegation_brief_in_conn(
    conn: &Connection,
    brief_id: &str,
) -> Result<Option<DelegationBriefRecord>, StoreError> {
    conn.query_row(
        "SELECT
            brief_id, workspace_id, owner_thread_id, bound_delegation_id, child_thread_id,
            route_kind, revision, title, content, acceptance_criteria_json,
            content_sha256, revoked_at_ms, created_at_ms, updated_at_ms
         FROM delegation_briefs
         WHERE brief_id = ?1",
        params![brief_id],
        |row| {
            let criteria_json: String = row.get(9)?;
            let acceptance_criteria: Vec<String> =
                serde_json::from_str(&criteria_json).unwrap_or_default();
            Ok(DelegationBriefRecord {
                brief_id: row.get(0)?,
                workspace_id: row.get(1)?,
                owner_thread_id: row.get(2)?,
                bound_delegation_id: row.get(3)?,
                child_thread_id: row.get(4)?,
                route_kind: row.get(5)?,
                revision: row.get(6)?,
                title: row.get(7)?,
                content: row.get(8)?,
                acceptance_criteria,
                content_sha256: row.get(10)?,
                revoked_at_ms: row.get(11)?,
                created_at_ms: row.get(12)?,
                updated_at_ms: row.get(13)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn read_verification_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<DelegationVerificationRecord> {
    Ok(DelegationVerificationRecord {
        verification_id: row.get(0)?,
        execution_delegation_id: row.get(1)?,
        execution_thread_id: row.get(2)?,
        execution_cwd: row.get(3)?,
        execution_worktree_branch: row.get(4)?,
        execution_result_cursor_seq: row.get(5)?,
        execution_result_item_id: row.get(6)?,
        execution_result_sha256: row.get(7)?,
        execution_turn_ref: row.get(8)?,
        requirements_revision: row.get(9)?,
        brief_id: row.get(10)?,
        brief_digest: row.get(11)?,
        workspace_content_fingerprint: row.get(12)?,
        review_delegation_id: row.get(13)?,
        review_thread_id: row.get(14)?,
        actual_execution_model: row.get(15)?,
        actual_review_model: row.get(16)?,
        require_distinct_model: row.get::<_, i64>(17)? != 0,
        candidate_verdict_status: row.get(18)?,
        candidate_verdict_summary: row.get(19)?,
        candidate_verdict_evidence_json: row.get(20)?,
        candidate_submitted_by: row.get(21)?,
        candidate_submitted_at_ms: row.get(22)?,
        candidate_review_turn_id: row.get(23)?,
        candidate_review_connection_gen: row.get(24)?,
        candidate_frozen_at_ms: row.get(25)?,
        tripwire_reason: row.get(26)?,
        verdict_status: row.get(27)?,
        verdict_summary: row.get(28)?,
        verdict_evidence_json: row.get(29)?,
        verdict_submitted_by: row.get(30)?,
        verdict_finalized_at_ms: row.get(31)?,
        created_at_ms: row.get(32)?,
        updated_at_ms: row.get(33)?,
    })
}

fn read_delegation_verification_in_conn(
    conn: &Connection,
    verification_id: &str,
) -> Result<Option<DelegationVerificationRecord>, StoreError> {
    conn.query_row(
        "SELECT
            verification_id, execution_delegation_id, execution_thread_id,
            execution_cwd, execution_worktree_branch,
            execution_result_cursor_seq, execution_result_item_id, execution_result_sha256,
            execution_turn_ref, requirements_revision, brief_id, brief_digest,
            workspace_content_fingerprint, review_delegation_id, review_thread_id,
            actual_execution_model, actual_review_model, require_distinct_model,
            candidate_verdict_status, candidate_verdict_summary, candidate_verdict_evidence_json,
            candidate_submitted_by, candidate_submitted_at_ms,
            candidate_review_turn_id, candidate_review_connection_gen, candidate_frozen_at_ms,
            tripwire_reason, verdict_status, verdict_summary, verdict_evidence_json,
            verdict_submitted_by, verdict_finalized_at_ms, created_at_ms, updated_at_ms
         FROM delegation_verifications
         WHERE verification_id = ?1",
        params![verification_id],
        read_verification_row,
    )
    .optional()
    .map_err(StoreError::from)
}

fn find_pending_verification_for_review_thread_in_conn(
    conn: &Connection,
    review_thread_id: &str,
) -> Result<Option<DelegationVerificationRecord>, StoreError> {
    conn.query_row(
        "SELECT
            verification_id, execution_delegation_id, execution_thread_id,
            execution_cwd, execution_worktree_branch,
            execution_result_cursor_seq, execution_result_item_id, execution_result_sha256,
            execution_turn_ref, requirements_revision, brief_id, brief_digest,
            workspace_content_fingerprint, review_delegation_id, review_thread_id,
            actual_execution_model, actual_review_model, require_distinct_model,
            candidate_verdict_status, candidate_verdict_summary, candidate_verdict_evidence_json,
            candidate_submitted_by, candidate_submitted_at_ms,
            candidate_review_turn_id, candidate_review_connection_gen, candidate_frozen_at_ms,
            tripwire_reason, verdict_status, verdict_summary, verdict_evidence_json,
            verdict_submitted_by, verdict_finalized_at_ms, created_at_ms, updated_at_ms
         FROM delegation_verifications
         WHERE review_thread_id = ?1
           AND verdict_status = 'pending'
           AND verdict_finalized_at_ms IS NULL
         ORDER BY created_at_ms DESC
         LIMIT 1",
        params![review_thread_id],
        read_verification_row,
    )
    .optional()
    .map_err(StoreError::from)
}

fn read_fact_receipt_in_conn(
    conn: &Connection,
    receipt_id: &str,
) -> Result<Option<FactDeliveryReceiptRecord>, StoreError> {
    conn.query_row(
        "SELECT
            receipt_id, thread_id, native_epoch, native_session_id,
            attempt_id, connection_generation, compaction_generation,
            thread_facts_revision, project_facts_revision, project_profile_revision,
            effective_digest, fact_ids_json, payload_sha256, payload_bytes,
            channel, request_ref, native_message_id, state, created_at_ms, updated_at_ms
         FROM fact_delivery_receipts
         WHERE receipt_id = ?1",
        params![receipt_id],
        |row| {
            let fact_ids_json: String = row.get(11)?;
            let fact_ids: Vec<String> = serde_json::from_str(&fact_ids_json).unwrap_or_default();
            let state_raw: String = row.get(17)?;
            Ok(FactDeliveryReceiptRecord {
                receipt_id: row.get(0)?,
                thread_id: row.get(1)?,
                native_epoch: row.get(2)?,
                native_session_id: row.get(3)?,
                attempt_id: row.get(4)?,
                connection_generation: row.get(5)?,
                compaction_generation: row.get(6)?,
                thread_facts_revision: row.get(7)?,
                project_facts_revision: row.get(8)?,
                project_profile_revision: row.get(9)?,
                effective_digest: row.get(10)?,
                fact_ids,
                payload_sha256: row.get(12)?,
                payload_bytes: usize::try_from(row.get::<_, i64>(13)?.max(0)).unwrap_or(0),
                channel: row.get(14)?,
                request_ref: row.get(15)?,
                native_message_id: row.get(16)?,
                state: FactReceiptState::from_code(&state_raw).unwrap_or(FactReceiptState::Staged),
                created_at_ms: row.get(18)?,
                updated_at_ms: row.get(19)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn read_pinned_fact_in_conn(
    conn: &Connection,
    fact_id: &str,
) -> Result<Option<PinnedFact>, StoreError> {
    conn.query_row(
        "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
         FROM pinned_facts
         WHERE fact_id = ?1",
        params![fact_id],
        read_pinned_fact_row,
    )
    .optional()
    .map_err(StoreError::from)
}

fn read_credential_guide_by_id_in_conn(
    conn: &Connection,
    guide_id: &str,
) -> Result<Option<(String, CredentialGuideSummary)>, StoreError> {
    conn.query_row(
        "SELECT project_id, guide_id, alias, purpose, allowed_actions_json, usage_hint,
                require_approval, revision, content_seq, revoked_at_ms
         FROM project_credential_guides
         WHERE guide_id = ?1",
        params![guide_id],
        |row| {
            let project_id: String = row.get(0)?;
            let actions_json: String = row.get(4)?;
            let allowed_actions: Vec<String> =
                serde_json::from_str(&actions_json).unwrap_or_default();
            Ok((
                project_id,
                CredentialGuideSummary {
                    guide_id: row.get(1)?,
                    alias: row.get(2)?,
                    purpose: row.get(3)?,
                    allowed_actions,
                    usage_hint: row.get(5)?,
                    require_approval: row.get::<_, i64>(6)? != 0,
                    revision: row.get(7)?,
                    content_seq: row.get(8)?,
                    revoked_at_ms: row.get(9)?,
                },
            ))
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn find_active_fact_by_topic_in_conn(
    conn: &Connection,
    scope_kind: FactScopeKind,
    thread_id: Option<&str>,
    project_id: Option<&str>,
    topic_key: &str,
) -> Result<Option<PinnedFact>, StoreError> {
    match scope_kind {
        FactScopeKind::Thread => {
            let Some(tid) = thread_id else {
                return Ok(None);
            };
            conn.query_row(
                "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                        content, byte_len, source_item_id, source_item_seq,
                        status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                        topic_key, content_seq
                 FROM pinned_facts
                 WHERE scope_kind = 'thread'
                   AND thread_id = ?1
                   AND topic_key = ?2
                   AND status = 'active'
                 LIMIT 1",
                params![tid, topic_key],
                read_pinned_fact_row,
            )
            .optional()
            .map_err(StoreError::from)
        }
        FactScopeKind::Project => {
            let Some(pid) = project_id else {
                return Ok(None);
            };
            conn.query_row(
                "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                        content, byte_len, source_item_id, source_item_seq,
                        status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                        topic_key, content_seq
                 FROM pinned_facts
                 WHERE scope_kind = 'project'
                   AND project_id = ?1
                   AND topic_key = ?2
                   AND status = 'active'
                 LIMIT 1",
                params![pid, topic_key],
                read_pinned_fact_row,
            )
            .optional()
            .map_err(StoreError::from)
        }
    }
}

fn find_credential_guide_by_alias_in_conn(
    conn: &Connection,
    project_id: &str,
    alias: &str,
) -> Result<Option<CredentialGuideSummary>, StoreError> {
    conn.query_row(
        "SELECT guide_id, alias, purpose, allowed_actions_json, usage_hint,
                require_approval, revision, content_seq, revoked_at_ms
         FROM project_credential_guides
         WHERE project_id = ?1 AND alias = ?2
         LIMIT 1",
        params![project_id, alias],
        |row| {
            let actions_json: String = row.get(3)?;
            let allowed_actions: Vec<String> =
                serde_json::from_str(&actions_json).unwrap_or_default();
            Ok(CredentialGuideSummary {
                guide_id: row.get(0)?,
                alias: row.get(1)?,
                purpose: row.get(2)?,
                allowed_actions,
                usage_hint: row.get(4)?,
                require_approval: row.get::<_, i64>(5)? != 0,
                revision: row.get(6)?,
                content_seq: row.get(7)?,
                revoked_at_ms: row.get(8)?,
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn supersede_pending_proposals_for_fact_scope_in_tx(
    tx: &Transaction<'_>,
    scope_kind: FactScopeKind,
    thread_id: Option<&str>,
    project_id: &str,
    topic_key: &str,
    exclude_proposal_id: Option<&str>,
    superseded_by: Option<&str>,
    now_ms: i64,
) -> Result<(Vec<String>, Vec<String>), StoreError> {
    let mut rows_found: Vec<(String, String)> = Vec::new();
    match scope_kind {
        FactScopeKind::Thread => {
            if let Some(tid) = thread_id {
                let mut stmt = tx.prepare(
                    "SELECT proposal_id, thread_id
                     FROM context_proposals
                     WHERE status = 'pending'
                       AND thread_id = ?1
                       AND proposal_kind = 'fact'
                       AND merge_key = ?2
                       AND (?3 IS NULL OR proposal_id != ?3)",
                )?;
                let mapped = stmt.query_map(params![tid, topic_key, exclude_proposal_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                for r in mapped {
                    rows_found.push(r?);
                }
            }
        }
        FactScopeKind::Project => {
            let mut stmt = tx.prepare(
                "SELECT proposal_id, thread_id
                 FROM context_proposals
                 WHERE status = 'pending'
                   AND proposal_kind = 'fact'
                   AND merge_key = ?1
                   AND (
                       (?2 IS NOT NULL AND thread_id = ?2)
                       OR (project_id = ?3 AND suggested_scope = 'project')
                   )
                   AND (?4 IS NULL OR proposal_id != ?4)",
            )?;
            let mapped = stmt.query_map(
                params![topic_key, thread_id, project_id, exclude_proposal_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            for r in mapped {
                rows_found.push(r?);
            }
        }
    }

    let mut ids = Vec::with_capacity(rows_found.len());
    let mut affected_tids: Vec<String> = Vec::new();
    for (pid, tid) in rows_found {
        tx.execute(
            "UPDATE context_proposals
             SET status = 'superseded',
                 superseded_by_proposal_id = ?1,
                 updated_at_ms = ?2,
                 resolved_at_ms = ?2
             WHERE proposal_id = ?3 AND status = 'pending'",
            params![superseded_by, now_ms, pid],
        )?;
        ids.push(pid);
        if !affected_tids.contains(&tid) {
            affected_tids.push(tid);
        }
    }
    Ok((ids, affected_tids))
}

fn supersede_pending_proposals_for_credential_in_tx(
    tx: &Transaction<'_>,
    project_id: &str,
    alias: &str,
    exclude_proposal_id: Option<&str>,
    superseded_by: Option<&str>,
    now_ms: i64,
) -> Result<(Vec<String>, Vec<String>), StoreError> {
    let rows_found: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT proposal_id, thread_id
             FROM context_proposals
             WHERE status = 'pending'
               AND proposal_kind = 'credential_guide'
               AND project_id = ?1
               AND merge_key = ?2
               AND (?3 IS NULL OR proposal_id != ?3)",
        )?;
        let mapped = stmt.query_map(params![project_id, alias, exclude_proposal_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in mapped {
            out.push(r?);
        }
        out
    };
    let mut ids = Vec::with_capacity(rows_found.len());
    let mut affected_tids: Vec<String> = Vec::new();
    for (pid, tid) in rows_found {
        tx.execute(
            "UPDATE context_proposals
             SET status = 'superseded',
                 superseded_by_proposal_id = ?1,
                 updated_at_ms = ?2,
                 resolved_at_ms = ?2
             WHERE proposal_id = ?3 AND status = 'pending'",
            params![superseded_by, now_ms, pid],
        )?;
        ids.push(pid);
        if !affected_tids.contains(&tid) {
            affected_tids.push(tid);
        }
    }
    Ok((ids, affected_tids))
}

impl WorkbenchDb {
    /// Fetches a single context proposal row by `proposal_id` regardless of status (`WO-207`).
    pub fn get_context_proposal(
        &self,
        proposal_id: &str,
    ) -> Result<Option<ContextProposal>, StoreError> {
        self.conn
            .query_row(
                "SELECT proposal_id, thread_id, project_id, proposal_seq,
                        source_item_id, source_item_seq, payload_json, status, created_at_ms
                 FROM context_proposals
                 WHERE proposal_id = ?1",
                params![proposal_id],
                read_context_proposal_row,
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Lists all `pending` context proposals for `thread_id`, newest (`proposal_seq DESC`) first (`WO-164`).
    pub fn list_pending_context_proposals_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Vec<ContextProposal>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT proposal_id, thread_id, project_id, proposal_seq,
                    source_item_id, source_item_seq, payload_json, status, created_at_ms
             FROM context_proposals
             WHERE thread_id = ?1 AND status = 'pending'
             ORDER BY proposal_seq DESC",
        )?;
        let rows = stmt.query_map(params![thread_id], read_context_proposal_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Expires all `pending` proposals on `thread_id` (e.g. when disabling long-session optimization).
    pub fn expire_pending_context_proposals_for_thread(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let changed = self.conn.execute(
            "UPDATE context_proposals
             SET status = 'expired',
                 updated_at_ms = ?1,
                 resolved_at_ms = ?1
             WHERE thread_id = ?2 AND status = 'pending'",
            params![now_ms, thread_id],
        )?;
        Ok(changed)
    }

    /// Sets or clears the one-shot `approval_stop_pending` marker and marks context pending
    /// when toggling long-session optimization (`WO-164` §4.3).
    pub fn set_thread_approval_rule_toggle_state(
        &mut self,
        thread_id: &str,
        enabled: bool,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        let mut expired = 0usize;
        if enabled {
            tx.execute(
                "UPDATE thread_context_states
                 SET approval_stop_pending = 0,
                     sidecar_synced_digest = NULL,
                     delivery_status = 'pending',
                     updated_at_ms = ?1
                 WHERE thread_id = ?2",
                params![now_ms, thread_id],
            )?;
        } else {
            expired = tx.execute(
                "UPDATE context_proposals
                 SET status = 'expired',
                     updated_at_ms = ?1,
                     resolved_at_ms = ?1
                 WHERE thread_id = ?2 AND status = 'pending'",
                params![now_ms, thread_id],
            )?;
            let had_delivered: bool = tx
                .query_row(
                    "SELECT delivered_effective_digest IS NOT NULL
                     FROM thread_context_states
                     WHERE thread_id = ?1",
                    params![thread_id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(false);
            tx.execute(
                "UPDATE thread_context_states
                 SET approval_stop_pending = CASE WHEN ?1 != 0 THEN 1 ELSE approval_stop_pending END,
                     sidecar_synced_digest = NULL,
                     delivery_status = CASE WHEN ?1 != 0 OR delivery_status = 'unknown' THEN 'pending' ELSE delivery_status END,
                     updated_at_ms = ?2
                 WHERE thread_id = ?3",
                params![if had_delivered { 1_i64 } else { 0_i64 }, now_ms, thread_id],
            )?;
        }
        tx.commit()?;
        Ok(expired)
    }

    /// Preflights whether enabling the fixed approval rule on `thread_id` still fits within the
    /// hard 4096 B dynamic context budget (`WO-164` §4.3).
    pub fn preflight_enable_long_session_budget(
        &self,
        thread_id: &str,
    ) -> Result<(), ContextMutationError> {
        let mut eff = compute_effective_context_set_in_conn(&self.conn, thread_id, Vec::new())?;
        eff.approval_rule_enabled = true;
        eff.approval_rule_version = CONTEXT_APPROVAL_RULE_VERSION;
        eff.approval_stop_notice = false;
        eff.recompute_digest();
        if let crate::context::FactBlockRenderOutcome::Overflow {
            actual_bytes,
            max_bytes,
            over_by_bytes,
        } = crate::context::render_dynamic_context_block(
            &eff,
            crate::context::MAX_PINNED_FACTS_BYTES,
        ) {
            return Err(ContextMutationError::BudgetExceeded(format!(
                "开启超长会话优化固定审批规则后动态上下文超出上限：{actual_bytes} B > {max_bytes} B（超出 {over_by_bytes} B），请先精简或撤销部分固定事实"
            )));
        }
        Ok(())
    }

    /// Records the Codex native session ID that successfully registered the `context_propose`
    /// dynamic tool during `thread/start` or `thread/fork` (`WO-164` §4.4).
    pub fn record_codex_context_tool_sid(
        &mut self,
        thread_id: &str,
        native_session_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let sid = native_session_id.trim();
        if sid.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        ensure_thread_context_state_in_tx(&tx, thread_id, now_ms)?;
        tx.execute(
            "UPDATE thread_context_states
             SET codex_context_tool_sid = ?1,
                 updated_at_ms = ?2
             WHERE thread_id = ?3",
            params![sid, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically registers a model-submitted context retention proposal inside `BEGIN IMMEDIATE`
    /// (`WO-164` §5.6), enforcing thread opt-in, capability isolation, secret scan, idempotency,
    /// rate limiting, already-active check, ignore suppression, and timeline deduplication.
    pub fn propose_context(
        &mut self,
        params_in: ProposeContextParams,
        now_ms: i64,
    ) -> Result<ProposeContextOutcome, ContextMutationError> {
        let req_id = params_in.request_id.trim();
        if req_id.is_empty() || req_id.len() > 128 {
            return Err(ContextMutationError::InvalidProposal(
                "request_id 不能为空且长度不得超过 128 B".into(),
            ));
        }
        let normalized_payload = normalize_model_proposal_payload(params_in.payload)?;
        let payload_json = serde_json::to_string(&normalized_payload)?;
        let payload_digest = canonical_proposal_payload_digest(&normalized_payload);
        let proposal_kind = normalized_payload.kind();
        let merge_key = normalized_payload.merge_key().to_string();
        let suggested_scope = normalized_payload.suggested_scope();

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // 1. Verify caller thread, project ownership, capability_profile, and opt-in toggle.
        let thread_row: Option<(String, String)> = tx
            .query_row(
                "SELECT project_id, capability_profile FROM threads WHERE id = ?1",
                params![&params_in.thread_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((actual_project_id, cap_raw)) = thread_row else {
            return Err(ContextMutationError::NotFound(format!(
                "thread '{}' not found",
                params_in.thread_id
            )));
        };
        if actual_project_id != params_in.project_id {
            return Err(ContextMutationError::InvalidProposal(
                "提议目标 project_id 与调用会话归属不一致".into(),
            ));
        }
        if CapabilityProfile::from_code(&cap_raw)
            .unwrap_or_default()
            .is_readonly_review()
        {
            return Err(ContextMutationError::ReadOnlyReviewForbidden(
                "只读验收会话（readonly_review）禁止提交上下文保留建议".into(),
            ));
        }
        if !is_long_session_enabled_in_conn(&tx, &params_in.thread_id)? {
            return Err(ContextMutationError::OptimizationDisabled(
                "当前会话未开启「超长会话优化」，已拒绝提交保留建议".into(),
            ));
        }

        // 2. Check `(thread_id, request_id)` idempotency vs conflict (409).
        let existing_by_req: Option<(String, i64, String, String)> = tx
            .query_row(
                "SELECT proposal_id, proposal_seq, status, payload_json
                 FROM context_proposals
                 WHERE thread_id = ?1 AND request_id = ?2",
                params![&params_in.thread_id, req_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        if let Some((existing_id, existing_seq, existing_status_raw, existing_payload_json)) =
            existing_by_req
        {
            let existing_digest = serde_json::from_str::<ContextProposalPayload>(&existing_payload_json)
                .map(|p| canonical_proposal_payload_digest(&p))
                .unwrap_or_default();
            if existing_digest == payload_digest {
                tx.commit()?;
                return Ok(ProposeContextOutcome::Duplicate {
                    proposal_id: existing_id,
                    proposal_seq: existing_seq,
                    status: ContextProposalStatus::from_code(&existing_status_raw)
                        .unwrap_or(ContextProposalStatus::Pending),
                });
            }
            return Err(ContextMutationError::RequestIdConflict(format!(
                "request_id '{req_id}' 已绑定其他内容，拒绝覆盖（请使用新的 request_id）"
            )));
        }

        // 3. Stale source check: ignore strictly older source_item_seq than an already newer
        //    proposal on the same thread + kind + merge_key.
        if let Some(src_seq) = params_in.source_item_seq {
            let max_seen_src_seq: Option<i64> = tx
                .query_row(
                    "SELECT MAX(source_item_seq)
                     FROM context_proposals
                     WHERE thread_id = ?1
                       AND proposal_kind = ?2
                       AND merge_key = ?3
                       AND source_item_seq IS NOT NULL",
                    params![&params_in.thread_id, proposal_kind.code(), &merge_key],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            if let Some(max_seq) = max_seen_src_seq
                && src_seq < max_seq
            {
                tx.commit()?;
                return Ok(ProposeContextOutcome::Suppressed {
                    reason: format!(
                        "stale_source_item_seq: {src_seq} < latest {max_seq}"
                    ),
                });
            }
        }

        // 4. Check if identical content is ALREADY active in this thread's effective set.
        //    Per §5.6: if already active, first supersede any obsolete pending cards for this key
        //    and return `AlreadyActive` without creating an empty no-op approval card.
        let eff = compute_effective_context_set_in_conn(&tx, &params_in.thread_id, Vec::new())?;
        let is_already_active = match &normalized_payload {
            ContextProposalPayload::Fact {
                topic_key,
                fact_kind,
                content,
                suggested_scope: scope,
            } => eff.active_facts.iter().any(|f| {
                f.topic_key.as_deref() == Some(topic_key.as_str())
                    && f.scope_kind == *scope
                    && f.fact_kind == *fact_kind
                    && f.content == *content
            }),
            ContextProposalPayload::CredentialGuide {
                alias,
                purpose,
                allowed_actions,
                usage_hint,
                ..
            } => eff.credential_guides.iter().any(|g| {
                g.revoked_at_ms.is_none()
                    && g.alias == *alias
                    && g.purpose == *purpose
                    && g.allowed_actions == *allowed_actions
                    && g.usage_hint == *usage_hint
            }),
        };
        if is_already_active {
            let (superseded_ids, mut affected_tids) = match proposal_kind {
                ContextProposalKind::Fact => supersede_pending_proposals_for_fact_scope_in_tx(
                    &tx,
                    suggested_scope,
                    Some(&params_in.thread_id),
                    &actual_project_id,
                    &merge_key,
                    None,
                    None,
                    now_ms,
                )?,
                ContextProposalKind::CredentialGuide => {
                    supersede_pending_proposals_for_credential_in_tx(
                        &tx,
                        &actual_project_id,
                        &merge_key,
                        None,
                        None,
                        now_ms,
                    )?
                }
            };
            if !superseded_ids.is_empty() && !affected_tids.contains(&params_in.thread_id) {
                affected_tids.push(params_in.thread_id.clone());
            }
            tx.commit()?;
            return Ok(ProposeContextOutcome::AlreadyActive {
                superseded_count: superseded_ids.len(),
                affected_thread_ids: affected_tids,
            });
        }

        // 5. Check exact duplicate of an already-pending proposal on the same thread + key.
        let existing_pending: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT proposal_id, proposal_seq, payload_json
                 FROM context_proposals
                 WHERE thread_id = ?1
                   AND proposal_kind = ?2
                   AND merge_key = ?3
                   AND status = 'pending'
                 LIMIT 1",
                params![&params_in.thread_id, proposal_kind.code(), &merge_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((pid, pseq, pjson)) = existing_pending {
            let existing_digest = serde_json::from_str::<ContextProposalPayload>(&pjson)
                .map(|p| canonical_proposal_payload_digest(&p))
                .unwrap_or_default();
            if existing_digest == payload_digest {
                tx.commit()?;
                return Ok(ProposeContextOutcome::Duplicate {
                    proposal_id: pid,
                    proposal_seq: pseq,
                    status: ContextProposalStatus::Pending,
                });
            }
        }

        // 6. Suppress exact re-submission of a recently ignored payload if no newer approved/edited
        //    record has occurred since the ignore decision.
        let latest_ignored: Option<(i64, String)> = tx
            .query_row(
                "SELECT proposal_seq, payload_json
                 FROM context_proposals
                 WHERE thread_id = ?1
                   AND proposal_kind = ?2
                   AND merge_key = ?3
                   AND status = 'ignored'
                 ORDER BY proposal_seq DESC
                 LIMIT 1",
                params![&params_in.thread_id, proposal_kind.code(), &merge_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((ignored_seq, ignored_json)) = latest_ignored {
            let ignored_digest = serde_json::from_str::<ContextProposalPayload>(&ignored_json)
                .map(|p| canonical_proposal_payload_digest(&p))
                .unwrap_or_default();
            if ignored_digest == payload_digest {
                let newer_effective_seq: i64 = match proposal_kind {
                    ContextProposalKind::Fact => eff
                        .active_facts
                        .iter()
                        .filter(|f| f.topic_key.as_deref() == Some(merge_key.as_str()))
                        .map(|f| f.content_seq)
                        .max()
                        .unwrap_or(0),
                    ContextProposalKind::CredentialGuide => eff
                        .credential_guides
                        .iter()
                        .filter(|g| g.alias == merge_key)
                        .map(|g| g.content_seq)
                        .max()
                        .unwrap_or(0),
                };
                if newer_effective_seq <= ignored_seq {
                    tx.commit()?;
                    return Ok(ProposeContextOutcome::Suppressed {
                        reason: "previously_ignored_identical_proposal".into(),
                    });
                }
            }
        }

        // 7. Anti-spam rate limit & pending cap check (429).
        let window_start = now_ms.saturating_sub(PROPOSAL_RATE_LIMIT_WINDOW_MS);
        let recent_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM context_proposals
             WHERE thread_id = ?1 AND created_at_ms >= ?2",
            params![&params_in.thread_id, window_start],
            |row| row.get(0),
        )?;
        if usize::try_from(recent_count.max(0)).unwrap_or(0) >= MAX_PROPOSALS_PER_WINDOW {
            return Err(ContextMutationError::RateLimitReached(format!(
                "当前会话在 60 秒内提议过于频繁（上限 {MAX_PROPOSALS_PER_WINDOW} 次），请稍后再试"
            )));
        }

        // 8. Allocate monotonic proposal_id and journal proposal_seq BEFORE superseding old pending rows.
        let proposal_id = next_unique_id("cp", now_ms);
        let proposal_seq = allocate_context_journal_seq_in_tx(
            &tx,
            Some(&params_in.thread_id),
            "context.proposal.created",
            &serde_json::json!({
                "proposal_id": proposal_id,
                "proposal_kind": proposal_kind.code(),
                "merge_key": merge_key,
                "suggested_scope": suggested_scope.code(),
            }),
            now_ms,
        )?;

        // 9. Supersede matching old pending proposals FIRST (before inserting new pending so
        //    partial unique indexes `ux_context_proposals_pending_*` never conflict).
        let (superseded_ids, mut affected_tids) = match proposal_kind {
            ContextProposalKind::Fact => supersede_pending_proposals_for_fact_scope_in_tx(
                &tx,
                suggested_scope,
                Some(&params_in.thread_id),
                &actual_project_id,
                &merge_key,
                None,
                Some(&proposal_id),
                now_ms,
            )?,
            ContextProposalKind::CredentialGuide => {
                supersede_pending_proposals_for_credential_in_tx(
                    &tx,
                    &actual_project_id,
                    &merge_key,
                    None,
                    Some(&proposal_id),
                    now_ms,
                )?
            }
        };

        // Check pending cap AFTER superseding same-key pending cards so updating an existing
        // topic never gets falsely blocked by the distinct-pending cap.
        let pending_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM context_proposals
             WHERE thread_id = ?1 AND status = 'pending'",
            params![&params_in.thread_id],
            |row| row.get(0),
        )?;
        if usize::try_from(pending_count.max(0)).unwrap_or(0) >= MAX_PENDING_PROPOSALS_PER_THREAD {
            return Err(ContextMutationError::RateLimitReached(format!(
                "当前会话待审提议已达上限（{MAX_PENDING_PROPOSALS_PER_THREAD} 条），请等待用户处理后再提交新主题"
            )));
        }

        tx.execute(
            "INSERT INTO context_proposals (
                proposal_id, thread_id, project_id, request_id,
                proposal_kind, merge_key, suggested_scope, payload_json,
                source_item_id, source_item_seq, proposal_seq, status,
                superseded_by_proposal_id, resolved_kind, resolved_scope,
                resolved_record_id, resolved_revision,
                created_at_ms, updated_at_ms, resolved_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, 'pending',
                NULL, NULL, NULL,
                NULL, NULL,
                ?12, ?12, NULL
             )",
            params![
                proposal_id,
                params_in.thread_id,
                actual_project_id,
                req_id,
                proposal_kind.code(),
                merge_key,
                suggested_scope.code(),
                payload_json,
                params_in.source_item_id,
                params_in.source_item_seq,
                proposal_seq,
                now_ms,
            ],
        )?;
        tx.commit()?;

        if !affected_tids.contains(&params_in.thread_id) {
            affected_tids.push(params_in.thread_id.clone());
        }
        Ok(ProposeContextOutcome::Pending {
            proposal: ContextProposal {
                proposal_id,
                thread_id: params_in.thread_id,
                project_id: actual_project_id,
                proposal_seq,
                source_item_id: params_in.source_item_id,
                source_item_seq: params_in.source_item_seq,
                payload: normalized_payload,
                status: ContextProposalStatus::Pending,
                created_at_ms: now_ms,
            },
            superseded_count: superseded_ids.len(),
            affected_thread_ids: affected_tids,
        })
    }

    /// Atomically applies a human approval (with optional inline edits) or ignore decision to a
    /// pending proposal inside `BEGIN IMMEDIATE` (`WO-164` §5.7 / §7.1).
    pub fn resolve_context_proposal(
        &mut self,
        params_in: ResolveContextProposalParams,
        now_ms: i64,
    ) -> Result<ContextMutationResult, ContextMutationError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let existing_prop: Option<ContextProposal> = tx
            .query_row(
                "SELECT proposal_id, thread_id, project_id, proposal_seq,
                        source_item_id, source_item_seq, payload_json, status, created_at_ms
                 FROM context_proposals
                 WHERE proposal_id = ?1",
                params![&params_in.proposal_id],
                read_context_proposal_row,
            )
            .optional()?;
        let Some(prop) = existing_prop else {
            return Err(ContextMutationError::StaleProposal(format!(
                "提议 '{}' 不存在或已失效",
                params_in.proposal_id
            )));
        };
        if prop.thread_id != params_in.thread_id
            || prop.status != ContextProposalStatus::Pending
            || prop.proposal_seq != params_in.expected_proposal_seq
        {
            return Err(ContextMutationError::StaleProposal(format!(
                "提议 '{}' 已被更新或处理（当前状态={}，seq={}），请刷新后基于最新卡片操作",
                prop.proposal_id,
                prop.status.code(),
                prop.proposal_seq
            )));
        }

        let project_id = prop.project_id.clone();

        match params_in.decision {
            ContextProposalDecision::Ignore => {
                let changed = tx.execute(
                    "UPDATE context_proposals
                     SET status = 'ignored',
                         updated_at_ms = ?1,
                         resolved_at_ms = ?1
                     WHERE proposal_id = ?2
                       AND proposal_seq = ?3
                       AND status = 'pending'",
                    params![now_ms, &prop.proposal_id, params_in.expected_proposal_seq],
                )?;
                if changed != 1 {
                    return Err(ContextMutationError::StaleProposal(
                        "提议已被并发处理，忽略操作取消".into(),
                    ));
                }
                let _ = allocate_context_journal_seq_in_tx(
                    &tx,
                    Some(&prop.thread_id),
                    "context.proposal.ignored",
                    &serde_json::json!({
                        "proposal_id": prop.proposal_id,
                        "proposal_seq": prop.proposal_seq,
                    }),
                    now_ms,
                )?;
                tx.commit()?;
                Ok(ContextMutationResult {
                    project_id,
                    affected_thread_ids: vec![prop.thread_id],
                    resolved_fact: None,
                    resolved_guide: None,
                    superseded_proposal_ids: Vec::new(),
                })
            }
            ContextProposalDecision::KeepFact {
                scope,
                topic_key,
                fact_kind,
                content,
            } => {
                let norm_key = normalize_topic_key(&topic_key)?;
                let trimmed = content.trim();
                if trimmed.is_empty() {
                    return Err(ContextMutationError::InvalidProposal(
                        "固定事实内容不能为空".into(),
                    ));
                }
                if trimmed.len() > MAX_PROPOSAL_CONTENT_BYTES {
                    return Err(ContextMutationError::InvalidProposal(format!(
                        "固定事实内容超出 {MAX_PROPOSAL_CONTENT_BYTES} B 上限"
                    )));
                }
                ensure_no_managed_secret(trimmed, SecretSurface::PinnedFact)
                    .map_err(|err| ContextMutationError::SecretDetected(err.to_string()))?;

                let (tid_opt, pid_opt) = match scope {
                    FactScopeKind::Thread => (Some(prop.thread_id.as_str()), None),
                    FactScopeKind::Project => (None, Some(project_id.as_str())),
                };

                // Guard against newer pending proposals for the final target key.
                let has_newer_pending: bool = match scope {
                    FactScopeKind::Thread => tx.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM context_proposals
                            WHERE status = 'pending'
                              AND thread_id = ?1
                              AND proposal_kind = 'fact'
                              AND merge_key = ?2
                              AND proposal_seq > ?3
                         )",
                        params![&prop.thread_id, &norm_key, prop.proposal_seq],
                        |row| row.get(0),
                    )?,
                    FactScopeKind::Project => tx.query_row(
                        "SELECT EXISTS(
                            SELECT 1 FROM context_proposals
                            WHERE status = 'pending'
                              AND project_id = ?1
                              AND proposal_kind = 'fact'
                              AND suggested_scope = 'project'
                              AND merge_key = ?2
                              AND proposal_seq > ?3
                         )",
                        params![&project_id, &norm_key, prop.proposal_seq],
                        |row| row.get(0),
                    )?,
                };
                if has_newer_pending {
                    return Err(ContextMutationError::StaleProposal(format!(
                        "主题 '{norm_key}' 已有更新的待审提议，请基于最新卡片确认"
                    )));
                }

                // Optimistic concurrency target check (`ExpectedContextTarget`).
                let active_existing = find_active_fact_by_topic_in_conn(
                    &tx,
                    scope,
                    tid_opt,
                    pid_opt,
                    &norm_key,
                )?;
                match (&params_in.expected_target, &active_existing) {
                    (ExpectedContextTarget::Missing, None) => {}
                    (
                        ExpectedContextTarget::Existing {
                            record_id,
                            revision,
                        },
                        Some(existing),
                    ) if existing.fact_id == *record_id && existing.revision == *revision => {}
                    (ExpectedContextTarget::Missing, Some(existing)) => {
                        return Err(ContextMutationError::RevisionConflict(format!(
                            "目标作用域下主题 '{}' 已存在生效记录（{} · v{}），请刷新预览后再确认覆盖",
                            norm_key, existing.fact_id, existing.revision
                        )));
                    }
                    (ExpectedContextTarget::Existing { .. }, None) => {
                        return Err(ContextMutationError::RevisionConflict(format!(
                            "主题 '{}' 的原目标记录已被撤销或变更，请刷新预览后再确认",
                            norm_key
                        )));
                    }
                    (
                        ExpectedContextTarget::Existing { revision, .. },
                        Some(existing),
                    ) => {
                        return Err(ContextMutationError::RevisionConflict(format!(
                            "主题 '{}' 已被更新至 v{}（预期 v{}），请刷新后重试",
                            norm_key, existing.revision, revision
                        )));
                    }
                }

                // Compute next monotonic revision across all historical rows for `(scope, owner, topic_key)`.
                let max_hist_rev: i64 = match scope {
                    FactScopeKind::Thread => tx.query_row(
                        "SELECT COALESCE(MAX(revision), 0)
                         FROM pinned_facts
                         WHERE scope_kind = 'thread'
                           AND thread_id = ?1
                           AND topic_key = ?2",
                        params![&prop.thread_id, &norm_key],
                        |row| row.get(0),
                    )?,
                    FactScopeKind::Project => tx.query_row(
                        "SELECT COALESCE(MAX(revision), 0)
                         FROM pinned_facts
                         WHERE scope_kind = 'project'
                           AND project_id = ?1
                           AND topic_key = ?2",
                        params![&project_id, &norm_key],
                        |row| row.get(0),
                    )?,
                };
                let next_revision = max_hist_rev.saturating_add(1);
                let new_fact_id = next_unique_id("fact", now_ms);
                let content_seq = allocate_context_journal_seq_in_tx(
                    &tx,
                    Some(&prop.thread_id),
                    "context.proposal.approved_fact",
                    &serde_json::json!({
                        "proposal_id": prop.proposal_id,
                        "new_fact_id": new_fact_id,
                        "scope": scope.code(),
                        "topic_key": norm_key,
                        "revision": next_revision,
                    }),
                    now_ms,
                )?;

                // Atomically supersede existing active fact in same scope before inserting the new active row.
                if let Some(ref old_fact) = active_existing {
                    let superseded_rows = tx.execute(
                        "UPDATE pinned_facts
                         SET status = 'superseded',
                             superseded_by_fact_id = ?1,
                             updated_at_ms = ?2
                         WHERE fact_id = ?3
                           AND status = 'active'
                           AND revision = ?4",
                        params![new_fact_id, now_ms, &old_fact.fact_id, old_fact.revision],
                    )?;
                    if superseded_rows != 1 {
                        return Err(ContextMutationError::RevisionConflict(
                            "原生效事实被并发修改，已中止覆盖".into(),
                        ));
                    }
                }

                tx.execute(
                    "INSERT INTO pinned_facts (
                        fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                        content, byte_len, source_item_id, source_item_seq,
                        status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                        topic_key, content_seq
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6,
                        ?7, ?8, ?9, ?10,
                        'active', NULL, ?11, ?11,
                        ?12, ?13
                     )",
                    params![
                        new_fact_id,
                        scope.code(),
                        tid_opt,
                        pid_opt,
                        next_revision,
                        fact_kind.code(),
                        trimmed,
                        i64::try_from(trimmed.len()).unwrap_or(i64::MAX),
                        prop.source_item_id,
                        prop.source_item_seq,
                        now_ms,
                        norm_key,
                        content_seq,
                    ],
                )?;

                match scope {
                    FactScopeKind::Thread => {
                        ensure_thread_context_state_in_tx(&tx, &prop.thread_id, now_ms)?;
                        tx.execute(
                            "UPDATE thread_context_states
                             SET thread_facts_revision = thread_facts_revision + 1,
                                 sidecar_synced_digest = NULL,
                                 delivery_status = 'pending',
                                 updated_at_ms = ?1
                             WHERE thread_id = ?2",
                            params![now_ms, &prop.thread_id],
                        )?;
                    }
                    FactScopeKind::Project => {
                        ensure_project_context_profile_in_tx(&tx, &project_id, now_ms)?;
                        tx.execute(
                            "UPDATE project_context_profiles
                             SET project_facts_revision = project_facts_revision + 1,
                                 updated_at_ms = ?1
                             WHERE project_id = ?2",
                            params![now_ms, &project_id],
                        )?;
                        tx.execute(
                            "UPDATE thread_context_states
                             SET sidecar_synced_digest = NULL,
                                 delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                                 updated_at_ms = ?1
                             WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                            params![now_ms, &project_id],
                        )?;
                    }
                }

                // Hard 4096 B rendered budget check inside tx (rolls back on overflow!).
                validate_pinned_fact_budget_in_tx(&tx, scope, tid_opt, pid_opt).map_err(|err| {
                    match err {
                        StoreError::InvalidInput(msg) => ContextMutationError::BudgetExceeded(msg),
                        other => ContextMutationError::Store(other),
                    }
                })?;

                let changed = tx.execute(
                    "UPDATE context_proposals
                     SET status = 'approved',
                         resolved_kind = 'fact',
                         resolved_scope = ?1,
                         resolved_record_id = ?2,
                         resolved_revision = ?3,
                         updated_at_ms = ?4,
                         resolved_at_ms = ?4
                     WHERE proposal_id = ?5
                       AND proposal_seq = ?6
                       AND status = 'pending'",
                    params![
                        scope.code(),
                        new_fact_id,
                        next_revision,
                        now_ms,
                        &prop.proposal_id,
                        params_in.expected_proposal_seq,
                    ],
                )?;
                if changed != 1 {
                    return Err(ContextMutationError::StaleProposal(
                        "提议状态已被并发变更，已回滚本次批准".into(),
                    ));
                }

                // Supersede any other pending proposals targeting the same final scope + topic_key.
                let (superseded_ids, mut affected_tids) =
                    supersede_pending_proposals_for_fact_scope_in_tx(
                        &tx,
                        scope,
                        Some(&prop.thread_id),
                        &project_id,
                        &norm_key,
                        Some(&prop.proposal_id),
                        Some(&prop.proposal_id),
                        now_ms,
                    )?;
                let resolved_fact = read_pinned_fact_in_conn(&tx, &new_fact_id)?;
                tx.commit()?;

                if !affected_tids.contains(&prop.thread_id) {
                    affected_tids.push(prop.thread_id);
                }
                Ok(ContextMutationResult {
                    project_id,
                    affected_thread_ids: affected_tids,
                    resolved_fact,
                    resolved_guide: None,
                    superseded_proposal_ids: superseded_ids,
                })
            }
            ContextProposalDecision::RegisterCredentialGuide {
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
                        false,
                    )?;

                let has_newer_pending: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM context_proposals
                        WHERE status = 'pending'
                          AND project_id = ?1
                          AND proposal_kind = 'credential_guide'
                          AND merge_key = ?2
                          AND proposal_seq > ?3
                     )",
                    params![&project_id, &norm_alias, prop.proposal_seq],
                    |row| row.get(0),
                )?;
                if has_newer_pending {
                    return Err(ContextMutationError::StaleProposal(format!(
                        "凭证别名 '{norm_alias}' 已有更新的待审提议，请基于最新卡片确认"
                    )));
                }

                let existing_row =
                    find_credential_guide_by_alias_in_conn(&tx, &project_id, &norm_alias)?;
                let active_existing = existing_row
                    .as_ref()
                    .filter(|g| g.revoked_at_ms.is_none());
                match (&params_in.expected_target, active_existing) {
                    (ExpectedContextTarget::Missing, None) => {}
                    (
                        ExpectedContextTarget::Existing {
                            record_id,
                            revision,
                        },
                        Some(existing),
                    ) if existing.guide_id == *record_id && existing.revision == *revision => {}
                    (ExpectedContextTarget::Missing, Some(existing)) => {
                        return Err(ContextMutationError::RevisionConflict(format!(
                            "凭证别名 '{}' 已存在生效指引（{} · v{}），请刷新预览后再确认覆盖",
                            norm_alias, existing.guide_id, existing.revision
                        )));
                    }
                    (ExpectedContextTarget::Existing { .. }, None) => {
                        return Err(ContextMutationError::RevisionConflict(format!(
                            "凭证别名 '{}' 的原指引已被撤销，请刷新预览后再确认",
                            norm_alias
                        )));
                    }
                    (ExpectedContextTarget::Existing { revision, .. }, Some(existing)) => {
                        return Err(ContextMutationError::RevisionConflict(format!(
                            "凭证别名 '{}' 已被更新至 v{}（预期 v{}），请刷新后重试",
                            norm_alias, existing.revision, revision
                        )));
                    }
                }

                ensure_project_context_profile_in_tx(&tx, &project_id, now_ms)?;
                let actions_json = serde_json::to_string(&norm_actions)?;
                let (guide_id, next_revision) = if let Some(ref existing) = existing_row {
                    (existing.guide_id.clone(), existing.revision.saturating_add(1))
                } else {
                    (next_unique_id("cguide", now_ms), 1_i64)
                };
                let content_seq = allocate_context_journal_seq_in_tx(
                    &tx,
                    Some(&prop.thread_id),
                    "context.proposal.approved_credential_guide",
                    &serde_json::json!({
                        "proposal_id": prop.proposal_id,
                        "guide_id": guide_id,
                        "alias": norm_alias,
                        "revision": next_revision,
                    }),
                    now_ms,
                )?;

                if existing_row.is_some() {
                    tx.execute(
                        "UPDATE project_credential_guides
                         SET purpose = ?1,
                             allowed_actions_json = ?2,
                             usage_hint = ?3,
                             require_approval = ?4,
                             revision = ?5,
                             content_seq = ?6,
                             revoked_at_ms = NULL,
                             updated_at_ms = ?7
                         WHERE guide_id = ?8",
                        params![
                            norm_purpose,
                            actions_json,
                            norm_hint,
                            if eff_approval { 1_i64 } else { 0_i64 },
                            next_revision,
                            content_seq,
                            now_ms,
                            guide_id,
                        ],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO project_credential_guides (
                            guide_id, project_id, alias, purpose, allowed_actions_json,
                            usage_hint, require_approval, revision, content_seq,
                            revoked_at_ms, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, NULL, ?9, ?9)",
                        params![
                            guide_id,
                            project_id,
                            norm_alias,
                            norm_purpose,
                            actions_json,
                            norm_hint,
                            if eff_approval { 1_i64 } else { 0_i64 },
                            content_seq,
                            now_ms,
                        ],
                    )?;
                }

                tx.execute(
                    "UPDATE project_context_profiles
                     SET guides_revision = guides_revision + 1,
                         updated_at_ms = ?1
                     WHERE project_id = ?2",
                    params![now_ms, &project_id],
                )?;
                tx.execute(
                    "UPDATE thread_context_states
                     SET sidecar_synced_digest = NULL,
                         delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                         updated_at_ms = ?1
                     WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                    params![now_ms, &project_id],
                )?;

                validate_project_context_budget_in_tx(&tx, &project_id).map_err(|err| match err {
                    StoreError::InvalidInput(msg) => ContextMutationError::BudgetExceeded(msg),
                    other => ContextMutationError::Store(other),
                })?;

                let changed = tx.execute(
                    "UPDATE context_proposals
                     SET status = 'approved',
                         resolved_kind = 'credential_guide',
                         resolved_scope = 'project',
                         resolved_record_id = ?1,
                         resolved_revision = ?2,
                         updated_at_ms = ?3,
                         resolved_at_ms = ?3
                     WHERE proposal_id = ?4
                       AND proposal_seq = ?5
                       AND status = 'pending'",
                    params![
                        guide_id,
                        next_revision,
                        now_ms,
                        &prop.proposal_id,
                        params_in.expected_proposal_seq,
                    ],
                )?;
                if changed != 1 {
                    return Err(ContextMutationError::StaleProposal(
                        "提议状态已被并发变更，已回滚本次登记".into(),
                    ));
                }

                let (superseded_ids, mut affected_tids) =
                    supersede_pending_proposals_for_credential_in_tx(
                        &tx,
                        &project_id,
                        &norm_alias,
                        Some(&prop.proposal_id),
                        Some(&prop.proposal_id),
                        now_ms,
                    )?;
                let resolved_guide =
                    find_credential_guide_by_alias_in_conn(&tx, &project_id, &norm_alias)?;
                tx.commit()?;

                if !affected_tids.contains(&prop.thread_id) {
                    affected_tids.push(prop.thread_id);
                }
                Ok(ContextMutationResult {
                    project_id,
                    affected_thread_ids: affected_tids,
                    resolved_fact: None,
                    resolved_guide,
                    superseded_proposal_ids: superseded_ids,
                })
            }
        }
    }

    /// Optimistic-locked in-place human correction of an active archived `PinnedFact` (`WO-164` §7.1).
    ///
    /// Preserves `fact_id`, checks `status = 'active' AND revision = expected_revision`,
    /// scans secrets, allocates a new `content_seq`, bumps scope revision, validates the 4096 B
    /// rendered budget, and automatically supersedes stale pending proposals on matching topic keys.
    #[allow(clippy::too_many_arguments)]
    pub fn update_pinned_fact_checked(
        &mut self,
        fact_id: &str,
        expected_revision: i64,
        topic_key: Option<&str>,
        fact_kind: FactKind,
        content: &str,
        now_ms: i64,
    ) -> Result<ContextMutationResult, ContextMutationError> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err(ContextMutationError::InvalidProposal(
                "固定事实内容不能为空".into(),
            ));
        }
        if trimmed.len() > MAX_PROPOSAL_CONTENT_BYTES {
            return Err(ContextMutationError::InvalidProposal(format!(
                "固定事实内容超出 {MAX_PROPOSAL_CONTENT_BYTES} B 上限"
            )));
        }
        ensure_no_managed_secret(trimmed, SecretSurface::PinnedFact)
            .map_err(|err| ContextMutationError::SecretDetected(err.to_string()))?;

        let norm_topic_key = match topic_key.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(normalize_topic_key(raw)?),
            None => None,
        };

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = read_pinned_fact_in_conn(&tx, fact_id)? else {
            return Err(ContextMutationError::NotFound(format!(
                "pinned fact '{fact_id}' not found"
            )));
        };
        if existing.status != FactStatus::Active {
            return Err(ContextMutationError::InvalidProposal(
                "仅生效中（active）的固定事实允许原地编辑，已撤销或已替换记录不可直接修改".into(),
            ));
        }
        if existing.revision != expected_revision {
            return Err(ContextMutationError::RevisionConflict(format!(
                "该固定事实已被其他操作修改至 v{}（预期 v{}），请刷新后重试",
                existing.revision, expected_revision
            )));
        }

        // Check topic_key collision with another active fact in the same scope.
        if let Some(ref new_key) = norm_topic_key
            && let Some(other) = find_active_fact_by_topic_in_conn(
                &tx,
                existing.scope_kind,
                existing.thread_id.as_deref(),
                existing.project_id.as_deref(),
                new_key,
            )?
            && other.fact_id != existing.fact_id
        {
            return Err(ContextMutationError::RevisionConflict(format!(
                "同作用域下主题 '{}' 已存在另一条生效记录（{} · v{}），请改用不同主题键或先撤销冲突记录",
                new_key, other.fact_id, other.revision
            )));
        }

        let project_id = match existing.scope_kind {
            FactScopeKind::Project => existing.project_id.clone().unwrap_or_default(),
            FactScopeKind::Thread => {
                let tid = existing.thread_id.as_deref().unwrap_or_default();
                tx.query_row(
                    "SELECT project_id FROM threads WHERE id = ?1",
                    params![tid],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_default()
            }
        };

        let content_seq = allocate_context_journal_seq_in_tx(
            &tx,
            existing.thread_id.as_deref(),
            "context.fact.edited_in_place",
            &serde_json::json!({
                "fact_id": fact_id,
                "scope_kind": existing.scope_kind.code(),
                "topic_key": norm_topic_key,
                "revision": existing.revision + 1,
            }),
            now_ms,
        )?;

        let changed = tx.execute(
            "UPDATE pinned_facts
             SET content = ?1,
                 byte_len = ?2,
                 fact_kind = ?3,
                 topic_key = ?4,
                 revision = revision + 1,
                 content_seq = ?5,
                 updated_at_ms = ?6
             WHERE fact_id = ?7
               AND status = 'active'
               AND revision = ?8",
            params![
                trimmed,
                i64::try_from(trimmed.len()).unwrap_or(i64::MAX),
                fact_kind.code(),
                norm_topic_key.as_deref(),
                content_seq,
                now_ms,
                fact_id,
                expected_revision,
            ],
        )?;
        if changed != 1 {
            return Err(ContextMutationError::RevisionConflict(
                "固定事实在保存期间被并发修改，已取消写入".into(),
            ));
        }

        match existing.scope_kind {
            FactScopeKind::Thread => {
                if let Some(ref tid) = existing.thread_id {
                    ensure_thread_context_state_in_tx(&tx, tid, now_ms)?;
                    tx.execute(
                        "UPDATE thread_context_states
                         SET thread_facts_revision = thread_facts_revision + 1,
                             sidecar_synced_digest = NULL,
                             delivery_status = 'pending',
                             updated_at_ms = ?1
                         WHERE thread_id = ?2",
                        params![now_ms, tid],
                    )?;
                }
            }
            FactScopeKind::Project => {
                if let Some(ref pid) = existing.project_id {
                    ensure_project_context_profile_in_tx(&tx, pid, now_ms)?;
                    tx.execute(
                        "UPDATE project_context_profiles
                         SET project_facts_revision = project_facts_revision + 1,
                             updated_at_ms = ?1
                         WHERE project_id = ?2",
                        params![now_ms, pid],
                    )?;
                    tx.execute(
                        "UPDATE thread_context_states
                         SET sidecar_synced_digest = NULL,
                             delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                             updated_at_ms = ?1
                         WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
                        params![now_ms, pid],
                    )?;
                }
            }
        }

        validate_pinned_fact_budget_in_tx(
            &tx,
            existing.scope_kind,
            existing.thread_id.as_deref(),
            existing.project_id.as_deref(),
        )
        .map_err(|err| match err {
            StoreError::InvalidInput(msg) => ContextMutationError::BudgetExceeded(msg),
            other => ContextMutationError::Store(other),
        })?;

        // Automatically supersede any earlier pending proposals on old or new topic_key.
        let mut superseded_ids = Vec::new();
        let mut affected_tids = Vec::new();
        let mut keys_to_clear: Vec<&str> = Vec::new();
        if let Some(ref old_k) = existing.topic_key {
            keys_to_clear.push(old_k.as_str());
        }
        if let Some(ref new_k) = norm_topic_key
            && !keys_to_clear.contains(&new_k.as_str())
        {
            keys_to_clear.push(new_k.as_str());
        }
        for key in keys_to_clear {
            let (s_ids, a_tids) = supersede_pending_proposals_for_fact_scope_in_tx(
                &tx,
                existing.scope_kind,
                existing.thread_id.as_deref(),
                &project_id,
                key,
                None,
                None,
                now_ms,
            )?;
            superseded_ids.extend(s_ids);
            for tid in a_tids {
                if !affected_tids.contains(&tid) {
                    affected_tids.push(tid);
                }
            }
        }
        if let Some(ref tid) = existing.thread_id
            && !affected_tids.contains(tid)
        {
            affected_tids.push(tid.clone());
        }

        let updated_fact = read_pinned_fact_in_conn(&tx, fact_id)?;
        tx.commit()?;

        Ok(ContextMutationResult {
            project_id,
            affected_thread_ids: affected_tids,
            resolved_fact: updated_fact,
            resolved_guide: None,
            superseded_proposal_ids: superseded_ids,
        })
    }

    /// Optimistic-locked in-place human correction of an active `project_credential_guides` row
    /// strictly by `(guide_id, expected_revision)` (`WO-164` §7.1).
    ///
    /// Preserves `guide_id` even when `alias` is renamed (preventing duplicate cards), runs secret
    /// scanning, increments row `revision` + `guides_revision`, checks rendered 4096 B budget,
    /// and supersedes stale pending credential proposals for old & new aliases.
    #[allow(clippy::too_many_arguments)]
    pub fn update_project_credential_guide_checked(
        &mut self,
        guide_id: &str,
        expected_revision: i64,
        alias: &str,
        purpose: &str,
        allowed_actions: &[String],
        usage_hint: &str,
        require_approval: bool,
        now_ms: i64,
    ) -> Result<ContextMutationResult, ContextMutationError> {
        let (norm_alias, norm_purpose, norm_actions, norm_hint, eff_approval) =
            normalize_credential_guide_fields(
                alias,
                purpose,
                allowed_actions,
                usage_hint,
                require_approval,
                false,
            )?;
        let actions_json = serde_json::to_string(&norm_actions)?;

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((project_id, existing)) = read_credential_guide_by_id_in_conn(&tx, guide_id)?
        else {
            return Err(ContextMutationError::NotFound(format!(
                "credential guide '{guide_id}' not found"
            )));
        };
        if existing.revoked_at_ms.is_some() {
            return Err(ContextMutationError::InvalidProposal(
                "已撤销的凭证指引不可直接原地编辑".into(),
            ));
        }
        if existing.revision != expected_revision {
            return Err(ContextMutationError::RevisionConflict(format!(
                "凭证指引 '{}' 已被修改至 v{}（预期 v{}），请刷新后重试",
                existing.alias, existing.revision, expected_revision
            )));
        }

        if norm_alias != existing.alias
            && let Some(other) =
                find_credential_guide_by_alias_in_conn(&tx, &project_id, &norm_alias)?
            && other.guide_id != existing.guide_id
        {
            return Err(ContextMutationError::RevisionConflict(format!(
                "凭证别名 '{}' 已被该项目内其他记录（{} · v{}）占用，请更换别名",
                norm_alias, other.guide_id, other.revision
            )));
        }

        ensure_project_context_profile_in_tx(&tx, &project_id, now_ms)?;
        let content_seq = allocate_context_journal_seq_in_tx(
            &tx,
            None,
            "context.credential_guide.edited_in_place",
            &serde_json::json!({
                "guide_id": guide_id,
                "project_id": project_id,
                "alias": norm_alias,
                "revision": existing.revision + 1,
            }),
            now_ms,
        )?;

        let changed = tx.execute(
            "UPDATE project_credential_guides
             SET alias = ?1,
                 purpose = ?2,
                 allowed_actions_json = ?3,
                 usage_hint = ?4,
                 require_approval = ?5,
                 revision = revision + 1,
                 content_seq = ?6,
                 updated_at_ms = ?7
             WHERE guide_id = ?8
               AND revoked_at_ms IS NULL
               AND revision = ?9",
            params![
                norm_alias,
                norm_purpose,
                actions_json,
                norm_hint,
                if eff_approval { 1_i64 } else { 0_i64 },
                content_seq,
                now_ms,
                guide_id,
                expected_revision,
            ],
        )?;
        if changed != 1 {
            return Err(ContextMutationError::RevisionConflict(
                "凭证指引在保存期间被并发修改，已取消写入".into(),
            ));
        }

        tx.execute(
            "UPDATE project_context_profiles
             SET guides_revision = guides_revision + 1,
                 updated_at_ms = ?1
             WHERE project_id = ?2",
            params![now_ms, &project_id],
        )?;
        tx.execute(
            "UPDATE thread_context_states
             SET sidecar_synced_digest = NULL,
                 delivery_status = CASE WHEN delivery_status = 'synced' THEN 'pending' ELSE delivery_status END,
                 updated_at_ms = ?1
             WHERE thread_id IN (SELECT id FROM threads WHERE project_id = ?2)",
            params![now_ms, &project_id],
        )?;

        validate_project_context_budget_in_tx(&tx, &project_id).map_err(|err| match err {
            StoreError::InvalidInput(msg) => ContextMutationError::BudgetExceeded(msg),
            other => ContextMutationError::Store(other),
        })?;

        let mut superseded_ids = Vec::new();
        let mut affected_tids = Vec::new();
        for alias_key in [&existing.alias, &norm_alias] {
            let (s_ids, a_tids) = supersede_pending_proposals_for_credential_in_tx(
                &tx,
                &project_id,
                alias_key,
                None,
                None,
                now_ms,
            )?;
            superseded_ids.extend(s_ids);
            for tid in a_tids {
                if !affected_tids.contains(&tid) {
                    affected_tids.push(tid);
                }
            }
        }

        let updated_guide = read_credential_guide_by_id_in_conn(&tx, guide_id)?.map(|(_, g)| g);
        tx.commit()?;

        Ok(ContextMutationResult {
            project_id,
            affected_thread_ids: affected_tids,
            resolved_fact: None,
            resolved_guide: updated_guide,
            superseded_proposal_ids: superseded_ids,
        })
    }
}

fn list_pinned_facts_for_thread_in_conn(
    conn: &Connection,
    thread_id: &str,
    active_only: bool,
) -> Result<Vec<PinnedFact>, StoreError> {
    let sql = if active_only {
        "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
         FROM pinned_facts
         WHERE scope_kind = 'thread' AND thread_id = ?1 AND status = 'active'
         ORDER BY created_at_ms ASC, fact_id ASC"
    } else {
        "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
         FROM pinned_facts
         WHERE scope_kind = 'thread' AND thread_id = ?1
         ORDER BY created_at_ms ASC, fact_id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![thread_id], read_pinned_fact_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn list_pinned_facts_for_project_in_conn(
    conn: &Connection,
    project_id: &str,
    active_only: bool,
) -> Result<Vec<PinnedFact>, StoreError> {
    let sql = if active_only {
        "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
         FROM pinned_facts
         WHERE scope_kind = 'project' AND project_id = ?1 AND status = 'active'
         ORDER BY created_at_ms ASC, fact_id ASC"
    } else {
        "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
         FROM pinned_facts
         WHERE scope_kind = 'project' AND project_id = ?1
         ORDER BY created_at_ms ASC, fact_id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![project_id], read_pinned_fact_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn list_project_credential_guides_in_conn(
    conn: &Connection,
    project_id: &str,
    include_revoked: bool,
) -> Result<Vec<CredentialGuideSummary>, StoreError> {
    let sql = if include_revoked {
        "SELECT guide_id, alias, purpose, allowed_actions_json, usage_hint,
                require_approval, revision, content_seq, revoked_at_ms
         FROM project_credential_guides
         WHERE project_id = ?1
         ORDER BY revoked_at_ms IS NOT NULL ASC, alias ASC"
    } else {
        "SELECT guide_id, alias, purpose, allowed_actions_json, usage_hint,
                require_approval, revision, content_seq, revoked_at_ms
         FROM project_credential_guides
         WHERE project_id = ?1 AND revoked_at_ms IS NULL
         ORDER BY alias ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![project_id], |row| {
        let actions_json: String = row.get(3)?;
        let allowed_actions: Vec<String> = serde_json::from_str(&actions_json).unwrap_or_default();
        Ok(CredentialGuideSummary {
            guide_id: row.get(0)?,
            alias: row.get(1)?,
            purpose: row.get(2)?,
            allowed_actions,
            usage_hint: row.get(4)?,
            require_approval: row.get::<_, i64>(5)? != 0,
            revision: row.get(6)?,
            content_seq: row.get(7)?,
            revoked_at_ms: row.get(8)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Computes the live [`EffectiveContextSet`] for `thread_id` on an arbitrary connection or open
/// transaction (`WO-160`, `T-18`, `P2-4`).
pub(crate) fn inherit_pinned_facts_for_fork_in_tx(
    tx: &Transaction<'_>,
    source_thread_id: &str,
    target_thread_id: &str,
    cutoff_seq: i64,
    is_native_agy_fork_from_legacy: bool,
    now_ms: i64,
) -> Result<usize, StoreError> {
    // Inherit security capability_profile strictly from source (fail closed if missing, `P1-09`).
    let src_profile: String = tx
        .query_row(
            "SELECT capability_profile FROM threads WHERE id = ?1",
            params![source_thread_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            StoreError::NotFound(format!(
                "source thread '{source_thread_id}' missing capability_profile during fork"
            ))
        })?;
    let parsed_profile = CapabilityProfile::from_code(&src_profile).ok_or_else(|| {
        StoreError::InvalidInput(format!(
            "source thread '{source_thread_id}' has invalid capability_profile '{src_profile}'"
        ))
    })?;
    if parsed_profile.is_readonly_review() {
        tx.execute(
            "UPDATE threads
             SET capability_profile = ?1,
                 permission_mode = ?2
             WHERE id = ?3",
            params![
                parsed_profile.code(),
                crate::model::CODEX_MODE_READ_ONLY_STRICT,
                target_thread_id,
            ],
        )?;
    } else {
        tx.execute(
            "UPDATE threads SET capability_profile = ?1 WHERE id = ?2",
            params![parsed_profile.code(), target_thread_id],
        )?;
    }

    ensure_thread_context_state_in_tx(tx, target_thread_id, now_ms)?;
    if is_native_agy_fork_from_legacy {
        tx.execute(
            "UPDATE thread_context_states
             SET agy_billing_provenance = 'legacy_custom_prompt_unknown',
                 updated_at_ms = ?1
             WHERE thread_id = ?2",
            params![now_ms, target_thread_id],
        )?;
    }

    let facts_to_copy: Vec<PinnedFact> = {
        let mut stmt = tx.prepare(
            "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                    content, byte_len, source_item_id, source_item_seq,
                    status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                    topic_key, content_seq
             FROM pinned_facts
             WHERE scope_kind = 'thread'
               AND thread_id = ?1
               AND status = 'active'
               AND (source_item_seq IS NULL OR source_item_seq <= ?2)
             ORDER BY created_at_ms ASC, fact_id ASC",
        )?;
        let rows = stmt.query_map(params![source_thread_id, cutoff_seq], read_pinned_fact_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };

    let mut copied = 0usize;
    for f in &facts_to_copy {
        let new_fact_id = next_unique_id("fact", now_ms);
        tx.execute(
            "INSERT INTO pinned_facts (
                fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                content, byte_len, source_item_id, source_item_seq,
                status, superseded_by_fact_id, created_at_ms, updated_at_ms,
                topic_key, content_seq
             ) VALUES (?1, 'thread', ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, 'active', NULL, ?9, ?9, ?10, ?11)",
            params![
                new_fact_id,
                target_thread_id,
                f.revision,
                f.fact_kind.code(),
                f.content,
                i64::try_from(f.byte_len).unwrap_or(i64::MAX),
                f.source_item_id,
                f.source_item_seq,
                now_ms,
                f.topic_key,
                f.content_seq,
            ],
        )?;
        copied += 1;
    }

    if copied > 0 {
        tx.execute(
            "UPDATE thread_context_states
             SET thread_facts_revision = thread_facts_revision + 1,
                 delivered_facts_revision = 0,
                 delivered_effective_digest = NULL,
                 delivery_status = 'pending',
                 updated_at_ms = ?1
             WHERE thread_id = ?2",
            params![now_ms, target_thread_id],
        )?;
    }

    Ok(copied)
}

pub(crate) fn compute_project_preflight_context_set_in_conn(
    conn: &Connection,
    project_id: &str,
) -> Result<EffectiveContextSet, StoreError> {
    let profile = read_project_context_profile_in_conn(conn, project_id)?;
    let project_facts_revision = profile.as_ref().map_or(0, |p| p.project_facts_revision);
    let project_profile_revision = profile
        .as_ref()
        .map_or(0, ProjectContextProfileRecord::combined_profile_revision);
    let active_facts = list_pinned_facts_for_project_in_conn(conn, project_id, true)?;
    let credential_guides = list_project_credential_guides_in_conn(conn, project_id, true)?;
    let project_conventions_delta = profile.as_ref().and_then(|p| {
        let text = p.conventions_text.trim();
        (!text.is_empty()).then(|| text.to_string())
    });
    let mut set = EffectiveContextSet {
        thread_id: String::new(),
        project_id: project_id.to_string(),
        thread_facts_revision: 0,
        project_facts_revision,
        project_profile_revision,
        approval_rule_enabled: false,
        approval_rule_version: 0,
        approval_stop_notice: false,
        active_facts,
        revoked_fact_notices: Vec::new(),
        project_conventions_delta,
        credential_guides,
        worktree_forbid_delta: Vec::new(),
        project_deleted_notice: false,
        revoked_all: false,
        effective_digest: String::new(),
    };
    set.recompute_digest();
    Ok(set)
}

fn validate_project_context_budget_in_tx(
    conn: &Connection,
    project_id: &str,
) -> Result<(), StoreError> {
    let proj_eff = compute_project_preflight_context_set_in_conn(conn, project_id)?;
    if let crate::context::FactBlockRenderOutcome::Overflow {
        actual_bytes,
        max_bytes,
        over_by_bytes,
    } = crate::context::render_dynamic_context_block(
        &proj_eff,
        crate::context::MAX_PINNED_FACTS_BYTES,
    ) {
        return Err(StoreError::InvalidInput(format!(
            "项目级动态上下文渲染后总字节数超出上限：{actual_bytes} B > {max_bytes} B（超出 {over_by_bytes} B），请精简或撤销部分事实/凭证指引后重试"
        )));
    }
    let mut stmt =
        conn.prepare("SELECT id FROM threads WHERE project_id = ?1 AND archived_at_ms IS NULL")?;
    let tids: Vec<String> = stmt
        .query_map(params![project_id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for tid in tids {
        let eff = compute_effective_context_set_in_conn(conn, &tid, Vec::new())?;
        if let crate::context::FactBlockRenderOutcome::Overflow {
            actual_bytes,
            max_bytes,
            over_by_bytes,
        } = crate::context::render_dynamic_context_block(
            &eff,
            crate::context::MAX_PINNED_FACTS_BYTES,
        ) {
            return Err(StoreError::InvalidInput(format!(
                "项目级上下文更新将导致会话 '{tid}' 动态上下文超出上限：{actual_bytes} B > {max_bytes} B（超出 {over_by_bytes} B），请先精简或撤销部分事实/凭证指引"
            )));
        }
    }
    Ok(())
}

fn validate_pinned_fact_budget_in_tx(
    conn: &Connection,
    scope_kind: FactScopeKind,
    thread_id: Option<&str>,
    project_id: Option<&str>,
) -> Result<(), StoreError> {
    match scope_kind {
        FactScopeKind::Thread => {
            if let Some(tid) = thread_id {
                let eff = compute_effective_context_set_in_conn(conn, tid, Vec::new())?;
                if let crate::context::FactBlockRenderOutcome::Overflow {
                    actual_bytes,
                    max_bytes,
                    over_by_bytes,
                } = crate::context::render_dynamic_context_block(
                    &eff,
                    crate::context::MAX_PINNED_FACTS_BYTES,
                ) {
                    return Err(StoreError::InvalidInput(format!(
                        "固定事实渲染后总字节数超出上限：{actual_bytes} B > {max_bytes} B（超出 {over_by_bytes} B），请精简或撤销部分固定事实后重试"
                    )));
                }
            }
        }
        FactScopeKind::Project => {
            if let Some(pid) = project_id {
                validate_project_context_budget_in_tx(conn, pid)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn compute_effective_context_set_in_conn(
    conn: &Connection,
    thread_id: &str,
    worktree_forbid_delta: Vec<String>,
) -> Result<EffectiveContextSet, StoreError> {
    let project_id: String = conn
        .query_row(
            "SELECT project_id FROM threads WHERE id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("thread '{thread_id}' not found")))?;

    let ctx_state = read_thread_context_state_in_conn(conn, thread_id)?;
    let profile = read_project_context_profile_in_conn(conn, &project_id)?;

    let thread_facts_revision = ctx_state.as_ref().map_or(0, |s| s.thread_facts_revision);
    let project_facts_revision = profile.as_ref().map_or(0, |p| p.project_facts_revision);
    let project_profile_revision = profile
        .as_ref()
        .map_or(0, ProjectContextProfileRecord::combined_profile_revision);
    let project_deleted_notice = ctx_state
        .as_ref()
        .and_then(|s| s.native_prefix_invalidated_reason.as_deref())
        == Some("project_deleted");

    let approval_rule_enabled = is_long_session_enabled_in_conn(conn, thread_id)?;
    let approval_rule_version = if approval_rule_enabled {
        CONTEXT_APPROVAL_RULE_VERSION
    } else {
        0
    };
    let approval_stop_notice =
        !approval_rule_enabled && ctx_state.as_ref().is_some_and(|s| s.approval_stop_pending);

    let all_project_facts = list_pinned_facts_for_project_in_conn(conn, &project_id, false)?;
    let all_thread_facts = list_pinned_facts_for_thread_in_conn(conn, thread_id, false)?;
    // WO-164 §5.8: Unified cross-scope timeline merge by `(content_seq, updated_at_ms, fact_id)`.
    let active_facts = resolve_effective_facts(&all_project_facts, &all_thread_facts);

    let mut revoked_fact_notices = Vec::new();
    for f in &all_project_facts {
        if f.status == FactStatus::Revoked {
            let already_confirmed = ctx_state.as_ref().is_some_and(|s| {
                s.delivered_project_facts_revision >= project_facts_revision
                    && s.delivery_status == ContextDeliveryStatus::Synced
            });
            revoked_fact_notices.push(RevokedFactNotice {
                fact_id: f.fact_id.clone(),
                scope_kind: FactScopeKind::Project,
                updated_at_ms: f.updated_at_ms,
                already_confirmed,
            });
        }
    }
    for f in &all_thread_facts {
        if f.status == FactStatus::Revoked {
            let already_confirmed = ctx_state.as_ref().is_some_and(|s| {
                s.delivered_facts_revision >= thread_facts_revision
                    && s.delivery_status == ContextDeliveryStatus::Synced
            });
            revoked_fact_notices.push(RevokedFactNotice {
                fact_id: f.fact_id.clone(),
                scope_kind: FactScopeKind::Thread,
                updated_at_ms: f.updated_at_ms,
                already_confirmed,
            });
        }
    }

    let credential_guides = list_project_credential_guides_in_conn(conn, &project_id, true)?;

    let project_conventions_delta = profile.as_ref().and_then(|p| {
        let text = p.conventions_text.trim();
        if text.is_empty() {
            return None;
        }
        let delivered_prof = ctx_state
            .as_ref()
            .map_or(0, |s| s.delivered_project_profile_revision);
        let has_frozen = ctx_state
            .as_ref()
            .and_then(|s| s.frozen_prefix_hash.as_deref())
            .is_some();
        if !has_frozen || p.combined_profile_revision() > delivered_prof {
            Some(text.to_string())
        } else {
            None
        }
    });

    let revoked_all = active_facts.is_empty()
        && (!revoked_fact_notices.is_empty()
            || thread_facts_revision > 0
            || project_facts_revision > 0);

    let mut set = EffectiveContextSet {
        thread_id: thread_id.to_string(),
        project_id,
        thread_facts_revision,
        project_facts_revision,
        project_profile_revision,
        approval_rule_enabled,
        approval_rule_version,
        approval_stop_notice,
        active_facts,
        revoked_fact_notices,
        project_conventions_delta,
        credential_guides,
        worktree_forbid_delta,
        project_deleted_notice,
        revoked_all,
        effective_digest: String::new(),
    };
    set.recompute_digest();
    Ok(set)
}
