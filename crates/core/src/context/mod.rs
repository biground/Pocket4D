//! Unified session context injection, secret scanning, frozen static prefixes,
//! durable pinned facts, wire envelopes, managed delegation skill, Pi sidecar guard,
//! and host-level delegation route resolution (`WO-160`).
//!
//! Pure, GPUI-free domain logic shared by `workbench-core`, `p4d-cli`, and `workbench-app`.

pub mod envelope;
pub mod facts;
pub mod pi_extension;
pub mod prefix;
pub mod proposals;
pub mod routes;
pub mod secrets;
pub mod skill;

/// Maximum UTF-8 byte budget for the static Pocket4D software framing section.
pub const MAX_STATIC_SOFTWARE_BYTES: usize = 1024;
/// Maximum UTF-8 byte budget for project conventions included in the frozen prefix.
pub const MAX_PROJECT_CONVENTIONS_BYTES: usize = 2048;
/// Maximum UTF-8 byte budget for baseline worktree forbid framing in the frozen prefix.
pub const MAX_WORKTREE_FRAMING_BYTES: usize = 512;
/// Maximum total UTF-8 byte budget for a frozen static session prefix (`1024 + 2048 + 512`).
pub const MAX_FROZEN_PREFIX_BYTES: usize = 3584;
/// Maximum final rendered UTF-8 byte budget for dynamic pinned facts & policy notices.
pub const MAX_PINNED_FACTS_BYTES: usize = 4096;
/// Maximum UTF-8 byte budget for Agy's concise first-turn bootstrap hint.
pub const MAX_AGY_BOOTSTRAP_BYTES: usize = 260;
/// Current canonical template version for frozen prefixes & dynamic context envelopes.
pub const CONTEXT_TEMPLATE_VERSION: i64 = 1;

/// Concise first-turn bootstrap hint injected once per `(native_epoch, compaction_generation)`
/// on Agy ordinary turns (never sent via `_meta.antigravity.systemPrompt.append`).
pub const AGY_FIRST_TURN_BOOTSTRAP_WITH_SKILL: &str =
    "Pocket4D env active ($P4D_CLI_PATH/$P4D_CONTROL_PIPE/$P4D_SESSION_TOKEN). Use skill p4d-delegation or $P4D_CLI_PATH --help. For delays use p4d-cli schedule wake & end turn (NEVER blocking native schedule). Never print P4D_SESSION_TOKEN.";

/// Fallback first-turn bootstrap hint when the managed `p4d-delegation` skill could not be
/// installed due to user conflict or disabled sync.
pub const AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL: &str =
    "Pocket4D env active ($P4D_CLI_PATH/$P4D_CONTROL_PIPE/$P4D_SESSION_TOKEN). Run $P4D_CLI_PATH --help for control/schedules. For delays use p4d-cli schedule wake & end turn (NEVER blocking native schedule). Never print P4D_SESSION_TOKEN.";

pub use envelope::{
    EnvelopeMeta, MANAGED_ENVELOPE_CLOSE, MANAGED_ENVELOPE_OPEN_PREFIX, StripEnvelopeResult,
    strip_managed_context_envelope, wrap_wire_user_prompt,
};
pub use facts::{
    CredentialGuideSummary, EffectiveContextSet, FactBlockRenderOutcome, FactKind, FactScopeKind,
    FactStatus, PinnedFact, RevokedFactNotice, render_dynamic_context_block,
    resolve_effective_facts,
};
pub use proposals::{
    CONTEXT_APPROVAL_FIXED_RULE_TEXT, CONTEXT_APPROVAL_RULE_VERSION,
    CONTEXT_APPROVAL_STOP_NOTICE_TEXT, ContextProposal, ContextProposalDecision,
    ContextProposalKind, ContextProposalPayload, ContextProposalStatus, ExpectedContextTarget,
    MAX_CONTEXT_APPROVAL_RULE_BYTES, MAX_CONTEXT_MERGE_KEY_BYTES, MAX_PENDING_PROPOSALS_PER_THREAD,
    MAX_PROPOSAL_CONTENT_BYTES, MAX_PROPOSAL_REQUEST_BYTES, MAX_PROPOSALS_PER_WINDOW,
    PROPOSAL_RATE_LIMIT_WINDOW_MS, ProposalValidationError, canonical_proposal_payload_digest,
    normalize_credential_alias, normalize_credential_guide_fields,
    normalize_model_proposal_payload, normalize_topic_key,
};
pub use pi_extension::{
    MANAGED_PI_GUARD_FILENAME, MANAGED_PI_GUARD_MJS, PI_SIDECAR_SCHEMA_VERSION,
    PiContextSidecarPayload, ensure_managed_pi_guard_extension, invalidate_pi_sidecar_before_tx,
    publish_pi_sidecar_after_tx, read_pi_sidecar, remove_pi_sidecar_files_for_thread,
    sidecar_path_for,
};
pub use prefix::{
    FrozenPrefixError, FrozenPrefixInput, FrozenPrefixRecord, STATIC_SOFTWARE_PREFIX,
    compute_canonical_prefix, materialize_pi_prefix_file,
};
pub use routes::{
    CapabilityProfile, DelegationIntent, DelegationResolvedSource, DelegationReviewMode,
    DelegationRouteKind, DelegationRouteSpec, GlobalDelegationRoutes, ProjectDelegationOverride,
    ResolvedExecutionSnapshot, RouteResolveError, WORKSPACE_FINGERPRINT_MAX_BYTES,
    WORKSPACE_FINGERPRINT_TIMEOUT, compute_workspace_content_fingerprint, resolve_delegation_route,
};
pub use secrets::{
    ComposerPasteDecision, LiveHostTokenMatch, LiveHostTokenMatcher, SecretBlockError,
    SecretFinding, SecretKind, SecretPatternScanner, SecretScanResult, SecretSurface,
    classify_composer_paste, ensure_no_host_session_token, ensure_no_managed_secret,
    ensure_no_managed_secret_with_live_tokens, sanitize_diagnostic_log_text,
    scan_for_suspected_secrets, scan_for_suspected_secrets_with_live_tokens,
};
pub(crate) use secrets::{redact_secret_preview, register_live_host_token_matcher};
pub use skill::{
    MANAGED_DELEGATION_SKILL_MD, MANAGED_DELEGATION_SKILL_NAME, PREVIOUS_MANAGED_DIGESTS,
    SkillInstallStatus, current_skill_sha256, default_managed_skill_root,
    ensure_managed_delegation_skill, managed_delegation_skill_path,
};

#[cfg(test)]
mod tests;
