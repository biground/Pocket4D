//! SQLite v23 persistence for frozen prefixes, thread context states, compaction dedupe ledger,
//! durable pinned facts, two-phase fact delivery receipts, project context profiles, metadata-only
//! credential guides, scoped delegation briefs, and three-phase delegation verifications (`WO-160`).

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::context::{
    CapabilityProfile, CredentialGuideSummary, EffectiveContextSet, FactKind, FactScopeKind,
    FactStatus, FrozenPrefixRecord, GlobalDelegationRoutes, PinnedFact, ProjectDelegationOverride,
    RevokedFactNotice, SecretSurface, ensure_no_managed_secret,
};
use crate::model::HarnessKind;
use crate::peer::sha256_hex;

use super::{PREF_DELEGATION_ROUTES_JSON, StoreError, WorkbenchDb, next_unique_id};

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
    pub updated_at_ms: i64,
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
            delivery_status, pending_relay_excerpt, pending_relay_epoch, updated_at_ms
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
                    let harness = match harness_raw.to_ascii_lowercase().as_str() {
                        "pi" => HarnessKind::Pi,
                        "agy" => HarnessKind::Agy,
                        _ => HarnessKind::Codex,
                    };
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
            return Err(StoreError::InvalidInput("必留事实内容不能为空".into()));
        }
        ensure_no_managed_secret(trimmed, SecretSurface::PinnedFact)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;

        match scope_kind {
            FactScopeKind::Thread => {
                if thread_id.is_none() || project_id.is_some() {
                    return Err(StoreError::InvalidInput(
                        "thread 作用域必留事实必须仅指定 thread_id".into(),
                    ));
                }
            }
            FactScopeKind::Project => {
                if project_id.is_none() || thread_id.is_some() {
                    return Err(StoreError::InvalidInput(
                        "project 作用域必留事实必须仅指定 project_id".into(),
                    ));
                }
            }
        }

        let fact_id = next_unique_id("fact", now_ms);
        let byte_len = trimmed.len();
        let tx = self.conn.transaction()?;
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
                status, superseded_by_fact_id, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9, 'active', NULL, ?10, ?10)",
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
            ],
        )?;
        tx.commit()?;

        self.get_pinned_fact(&fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}'")))
    }

    /// Updates an active pinned fact's text, incrementing its `revision` and scope revision (`T-18`).
    pub fn update_pinned_fact(
        &mut self,
        fact_id: &str,
        new_content: &str,
        now_ms: i64,
    ) -> Result<PinnedFact, StoreError> {
        let trimmed = new_content.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput("必留事实内容不能为空".into()));
        }
        ensure_no_managed_secret(trimmed, SecretSurface::PinnedFact)
            .map_err(|err| StoreError::InvalidInput(err.to_string()))?;

        let existing = self
            .get_pinned_fact(fact_id)?
            .ok_or_else(|| StoreError::NotFound(format!("pinned fact '{fact_id}' not found")))?;
        if existing.status != FactStatus::Active {
            return Err(StoreError::InvalidInput(
                "仅 active 状态的必留事实可编辑".into(),
            ));
        }

        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE pinned_facts
             SET content = ?1,
                 byte_len = ?2,
                 revision = revision + 1,
                 updated_at_ms = ?3
             WHERE fact_id = ?4 AND status = 'active'",
            params![
                trimmed,
                i64::try_from(trimmed.len()).unwrap_or(i64::MAX),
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
        self.conn
            .query_row(
                "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                        content, byte_len, source_item_id, source_item_seq,
                        status, superseded_by_fact_id, created_at_ms, updated_at_ms
                 FROM pinned_facts
                 WHERE fact_id = ?1",
                params![fact_id],
                read_pinned_fact_row,
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Lists pinned facts for a thread (optionally only `active`).
    pub fn list_pinned_facts_for_thread(
        &self,
        thread_id: &str,
        active_only: bool,
    ) -> Result<Vec<PinnedFact>, StoreError> {
        let sql = if active_only {
            "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                    content, byte_len, source_item_id, source_item_seq,
                    status, superseded_by_fact_id, created_at_ms, updated_at_ms
             FROM pinned_facts
             WHERE scope_kind = 'thread' AND thread_id = ?1 AND status = 'active'
             ORDER BY created_at_ms ASC, fact_id ASC"
        } else {
            "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                    content, byte_len, source_item_id, source_item_seq,
                    status, superseded_by_fact_id, created_at_ms, updated_at_ms
             FROM pinned_facts
             WHERE scope_kind = 'thread' AND thread_id = ?1
             ORDER BY created_at_ms ASC, fact_id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![thread_id], read_pinned_fact_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Lists pinned facts for a project (optionally only `active`).
    pub fn list_pinned_facts_for_project(
        &self,
        project_id: &str,
        active_only: bool,
    ) -> Result<Vec<PinnedFact>, StoreError> {
        let sql = if active_only {
            "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                    content, byte_len, source_item_id, source_item_seq,
                    status, superseded_by_fact_id, created_at_ms, updated_at_ms
             FROM pinned_facts
             WHERE scope_kind = 'project' AND project_id = ?1 AND status = 'active'
             ORDER BY created_at_ms ASC, fact_id ASC"
        } else {
            "SELECT fact_id, scope_kind, thread_id, project_id, revision, fact_kind,
                    content, byte_len, source_item_id, source_item_seq,
                    status, superseded_by_fact_id, created_at_ms, updated_at_ms
             FROM pinned_facts
             WHERE scope_kind = 'project' AND project_id = ?1
             ORDER BY created_at_ms ASC, fact_id ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![project_id], read_pinned_fact_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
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
        let tx = self.conn.transaction()?;
        ensure_project_context_profile_in_tx(&tx, project_id, now_ms)?;
        tx.execute(
            "INSERT INTO project_credential_guides (
                guide_id, project_id, alias, purpose, allowed_actions_json,
                usage_hint, require_approval, revoked_at_ms, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?8)
             ON CONFLICT(project_id, alias) DO UPDATE SET
                purpose = excluded.purpose,
                allowed_actions_json = excluded.allowed_actions_json,
                usage_hint = excluded.usage_hint,
                require_approval = excluded.require_approval,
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
        let sql = if include_revoked {
            "SELECT guide_id, alias, purpose, allowed_actions_json, usage_hint, require_approval, revoked_at_ms
             FROM project_credential_guides
             WHERE project_id = ?1
             ORDER BY revoked_at_ms IS NOT NULL ASC, alias ASC"
        } else {
            "SELECT guide_id, alias, purpose, allowed_actions_json, usage_hint, require_approval, revoked_at_ms
             FROM project_credential_guides
             WHERE project_id = ?1 AND revoked_at_ms IS NULL
             ORDER BY alias ASC"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![project_id], |row| {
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
                revoked_at_ms: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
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
        let project_id: String = self
            .conn
            .query_row(
                "SELECT project_id FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("thread '{thread_id}' not found")))?;

        let ctx_state = read_thread_context_state_in_conn(&self.conn, thread_id)?;
        let profile = read_project_context_profile_in_conn(&self.conn, &project_id)?;

        let thread_facts_revision = ctx_state.as_ref().map_or(0, |s| s.thread_facts_revision);
        let project_facts_revision = profile.as_ref().map_or(0, |p| p.project_facts_revision);
        let project_profile_revision = profile
            .as_ref()
            .map_or(0, ProjectContextProfileRecord::combined_profile_revision);
        let project_deleted_notice = ctx_state
            .as_ref()
            .and_then(|s| s.native_prefix_invalidated_reason.as_deref())
            == Some("project_deleted");

        let mut active_facts = self.list_pinned_facts_for_project(&project_id, true)?;
        active_facts.extend(self.list_pinned_facts_for_thread(thread_id, true)?);

        // Collect revoked facts from both thread & project scopes.
        let mut revoked_fact_notices = Vec::new();
        for f in self.list_pinned_facts_for_project(&project_id, false)? {
            if f.status == FactStatus::Revoked {
                let already_confirmed = ctx_state.as_ref().is_some_and(|s| {
                    s.delivered_project_facts_revision >= project_facts_revision
                        && s.delivery_status == ContextDeliveryStatus::Synced
                });
                revoked_fact_notices.push(RevokedFactNotice {
                    fact_id: f.fact_id,
                    scope_kind: FactScopeKind::Project,
                    updated_at_ms: f.updated_at_ms,
                    already_confirmed,
                });
            }
        }
        for f in self.list_pinned_facts_for_thread(thread_id, false)? {
            if f.status == FactStatus::Revoked {
                let already_confirmed = ctx_state.as_ref().is_some_and(|s| {
                    s.delivered_facts_revision >= thread_facts_revision
                        && s.delivery_status == ContextDeliveryStatus::Synced
                });
                revoked_fact_notices.push(RevokedFactNotice {
                    fact_id: f.fact_id,
                    scope_kind: FactScopeKind::Thread,
                    updated_at_ms: f.updated_at_ms,
                    already_confirmed,
                });
            }
        }

        let credential_guides = self.list_project_credential_guides(&project_id, true)?;

        // Emit project conventions dynamically when changed after frozen prefix or when no frozen
        // prefix exists yet (e.g. Agy).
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
        Ok(rows > 0)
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
                tx.execute(
                    "UPDATE thread_context_states
                     SET delivered_facts_revision = ?1,
                         delivered_project_facts_revision = ?2,
                         delivered_project_profile_revision = ?3,
                         delivered_effective_digest = ?4,
                         agy_bootstrap_delivered_epoch = CASE WHEN ?5 != 0 THEN ?6 ELSE agy_bootstrap_delivered_epoch END,
                         agy_bootstrap_delivered_generation = CASE WHEN ?5 != 0 THEN ?7 ELSE agy_bootstrap_delivered_generation END,
                         delivery_status = 'synced',
                         updated_at_ms = ?8
                     WHERE thread_id = ?9",
                    params![
                        receipt.thread_facts_revision,
                        receipt.project_facts_revision,
                        receipt.project_profile_revision,
                        receipt.effective_digest,
                        if p.agy_bootstrap_included { 1_i64 } else { 0_i64 },
                        receipt.native_epoch,
                        receipt.compaction_generation,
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
