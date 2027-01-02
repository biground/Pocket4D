//! Unified per-engine context injection, write-before-wire receipt staging, two-phase
//! confirmation, Pi sidecar Step-0 invalidation/reconciliation, and three-category dispatch
//! failure routing (`WO-160` Phase 2).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::context::{
    AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL, AGY_FIRST_TURN_BOOTSTRAP_WITH_SKILL,
    CONTEXT_TEMPLATE_VERSION, ContextProposalPayload, EnvelopeMeta, FactBlockRenderOutcome,
    FactKind, FactScopeKind, FrozenPrefixInput, FrozenPrefixRecord, MAX_PINNED_FACTS_BYTES,
    MAX_PROPOSAL_REQUEST_BYTES, PI_SIDECAR_SCHEMA_VERSION, PiContextSidecarPayload,
    compute_canonical_prefix, default_managed_skill_root, ensure_managed_delegation_skill,
    ensure_managed_pi_guard_extension, invalidate_pi_sidecar_before_tx, materialize_pi_prefix_file,
    publish_pi_sidecar_after_tx, read_pi_sidecar, render_dynamic_context_block, sidecar_path_for,
    wrap_wire_user_prompt,
};
use crate::harness::codex::{CodexClient, CodexClientRole, CodexLaunchConfig};
use crate::model::{
    HarnessKind, PendingHandoffReplayInput, ThreadRunState, ThreadSummary,
    combine_handoff_band0_and_non_fact_body,
};
use crate::peer::sha256_hex;
use crate::store::{
    ConfirmFactReceiptParams, ContextDeliveryStatus, ContextObservabilityMode,
    DelegationVerificationRecord, FactDeliveryReceiptRecord, ProposeContextOutcome,
    ProposeContextParams, ReceiptConfirmOutcome, StageFactReceiptParams,
};

use super::*;

/// In-memory carrier holding an immutable non-fact handoff body across reclaim queues and
/// Codex's async `thread/start` window (`R3-P1-04`).
#[derive(Debug, Clone)]
pub(super) struct PendingHandoffCarrier {
    pub edge_id: String,
    pub non_fact_body: String,
    pub target_window_tokens: Option<u64>,
    pub replay_user_input: Option<PendingHandoffReplayInput>,
    pub initial_receipt_id: Option<String>,
    pub initial_effective_digest: Option<String>,
}

/// Failure/cancellation classification for settling an in-flight fact delivery receipt
/// (`WO-160` P1-02, R2-P1-03, R3-P1-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InFlightReceiptSettlementKind {
    /// Engine explicitly rejected the prompt before acceptance -> mark receipt `failed` and
    /// atomically restage a fresh `staged` `handoff_bundle` receipt so retries & crash recovery
    /// preserve `non_fact_body` and `replay_user_input`.
    ExplicitRejection,
    /// User/host explicitly cancelled the turn (`StopTurn` / `stop_reason == "cancelled"` /
    /// aborted prompt) -> mark receipt `failed`, clear persisted `thread_handoffs` pending
    /// carrier & memory carrier, and NEVER restage a new `staged` receipt.
    ExplicitCancel,
    /// Transport/timeout error with unknown server-side acceptance -> mark receipt `unknown` and
    /// drop `pending_handoff_carriers` (forbidding automatic resend).
    UnknownAcceptance,
}

/// Active fact delivery receipt tracked between final send-point staging and engine confirmation.
#[derive(Debug, Clone)]
pub(super) struct InFlightFactReceipt {
    pub receipt_id: String,
    pub attempt_id: String,
    pub connection_generation: Option<i64>,
    pub agy_bootstrap_included: bool,
    pub handoff_edge_id: Option<String>,
    pub clears_relay_excerpt: bool,
    /// Process-unique Agy ACP client instance owning the initial `session/prompt` (`P1-02`).
    pub agy_client_instance_id: Option<String>,
    /// Initial ACP JSON-RPC `request_id` for the staged prompt (never overwritten by steer) (`P1-02`).
    pub agy_initial_request_id: Option<i64>,
    /// Set once a concurrent Agy steer is injected into the same active turn so ambiguous
    /// `SessionUpdate` frames never prematurely confirm the initial receipt (`P1-02`).
    pub agy_concurrent_steer_seen: bool,
}

/// Merges crash-recovered `RateLimitRetry` images ahead of any newly attached images,
/// deduplicating by `sha256` (`WO-160` P1-04).
pub(super) fn merge_recovered_images(
    recovered: Option<Vec<ImageAttachment>>,
    incoming: Vec<ImageAttachment>,
) -> Vec<ImageAttachment> {
    let Some(mut merged) = recovered else {
        return incoming;
    };
    let mut seen: HashSet<String> = merged.iter().map(|img| img.sha256.clone()).collect();
    for img in incoming {
        if seen.insert(img.sha256.clone()) {
            merged.push(img);
        }
    }
    merged
}

/// Prepared wire payload produced strictly at the final engine send point (NEVER in `dispatch.rs`).
#[derive(Debug, Clone)]
pub(super) struct PreparedWirePayload {
    pub wire_content: String,
    pub staged_receipt: Option<InFlightFactReceipt>,
    pub recovered_images: Option<Vec<ImageAttachment>>,
}

/// Default maximum wall-clock wait for a Codex `thread/compact/start` completion signal before
/// clearing `auto_compacting` and draining queued mailbox/watch traffic (`WO-160` P1-07).
pub(super) const DEFAULT_CODEX_COMPACT_TIMEOUT: Duration = Duration::from_secs(90);

/// Consolidated WO-160 context runtime & dual-client ReadOnlyReview state embedded in [`CoreWorker`].
pub(super) struct ContextRuntimeState {
    pub enable_managed_skill_sync: bool,
    pub enable_managed_pi_extension: bool,
    pub managed_skill_root: Option<PathBuf>,
    pub managed_skill_active: bool,
    pub in_flight_receipts: HashMap<String, InFlightFactReceipt>,
    /// Persisted `state = 'unknown'` receipts loaded at startup awaiting native readback or
    /// manual user disposal (`WO-160` P1-03).
    pub pending_unknown_receipts: HashMap<String, FactDeliveryReceiptRecord>,
    pub pending_handoff_carriers: HashMap<String, PendingHandoffCarrier>,
    pub pending_agy_manual_compact_windows: HashMap<String, (Option<i64>, i64)>,
    /// Active Codex `thread/compact/start` invocations keyed by `local_tid -> (client_role, started_at)`
    /// for role-isolated disconnect cleanup & completion-timeout recovery (`WO-160` P1-07).
    pub pending_codex_compact_threads: HashMap<String, (CodexClientRole, Instant)>,
    pub codex_compact_timeout: Duration,
    /// Tracks threads whose active Pi sidecar projection failed Step-0 invalidation and was
    /// force-disabled/reclaimed (`R4-P1-01`).
    pub pi_sidecar_disabled_threads: HashSet<String>,
    // --- Phase 3: Dual-client ReadOnlyReview isolation (`R3-P0-01`) ---
    pub codex_review_factory: Option<CodexClientFactory>,
    pub codex_review_client: Option<CodexClient>,
    pub review_process_guard: crate::control::ReviewProcessGuard,
    /// Maps `native_tid -> (CodexClientRole, connection_generation)` for role-isolated attachment checks.
    pub attached_native_thread_meta: HashMap<String, (CodexClientRole, u64)>,
    /// Verified `(native_tid, connection_generation)` pairs whose `thread/start`/`thread/resume`
    /// returned raw `sandbox ∈ {readOnly, read-only} && approvalPolicy == never`.
    pub verified_strict_readonly_threads: HashSet<(String, u64)>,
    /// Maps active local `thread_id -> CodexClientRole` owning its active Codex turn.
    pub active_turn_roles: HashMap<String, CodexClientRole>,
    /// Maps `interaction_id -> CodexClientRole` for pending Codex ServerRequests.
    pub pending_server_request_roles: HashMap<String, CodexClientRole>,
}

impl Default for ContextRuntimeState {
    fn default() -> Self {
        Self {
            enable_managed_skill_sync: false,
            enable_managed_pi_extension: false,
            managed_skill_root: None,
            managed_skill_active: false,
            in_flight_receipts: HashMap::new(),
            pending_unknown_receipts: HashMap::new(),
            pending_handoff_carriers: HashMap::new(),
            pending_agy_manual_compact_windows: HashMap::new(),
            pending_codex_compact_threads: HashMap::new(),
            codex_compact_timeout: DEFAULT_CODEX_COMPACT_TIMEOUT,
            pi_sidecar_disabled_threads: HashSet::new(),
            codex_review_factory: None,
            codex_review_client: None,
            review_process_guard: crate::control::ReviewProcessGuard::default(),
            attached_native_thread_meta: HashMap::new(),
            verified_strict_readonly_threads: HashSet::new(),
            active_turn_roles: HashMap::new(),
            pending_server_request_roles: HashMap::new(),
        }
    }
}

impl CoreWorker {
    /// Resolves the data directory backing prompt prefix files, Pi sidecar JSONs, and managed Pi
    /// extensions (works seamlessly for both file-backed and in-memory runtimes).
    pub(super) fn context_data_dir(&self) -> PathBuf {
        if let Some(ref db_path) = self.db_file_path
            && let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            return parent.to_path_buf();
        }
        self.db
            .attachments_dir()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.db.attachments_dir().to_path_buf())
    }

    /// Fail-closed [`CodexClientRole`] resolver (`WO-160` P1-09): reads persisted SQLite
    /// `threads.capability_profile` and returns `Err` whenever the thread row is missing or the
    /// query fails so security-critical dispatch/permission/fork paths NEVER fall back to
    /// `Standard`.
    pub(super) fn try_codex_role_for_thread(
        &self,
        local_tid: &str,
    ) -> Result<CodexClientRole, String> {
        match self.db.get_thread_capability_profile(local_tid) {
            Ok(Some(profile)) => Ok(if profile.is_readonly_review() {
                CodexClientRole::ReadOnlyReview
            } else {
                CodexClientRole::Standard
            }),
            Ok(None) => Err(format!(
                "readonly_isolation_unverified: 会话 '{local_tid}' 缺少持久化 capability_profile，已按 fail-closed 拒绝执行"
            )),
            Err(err) => Err(format!(
                "readonly_isolation_unverified: 读取会话 '{local_tid}' 的 capability_profile 失败（{err}），已按 fail-closed 拒绝执行"
            )),
        }
    }

    /// Best-effort [`CodexClientRole`] helper for cleanup/filtering paths. Security-critical
    /// dispatch, permission, and fork paths MUST call [`Self::try_codex_role_for_thread`] instead.
    pub(super) fn codex_role_for_thread(&self, local_tid: &str) -> CodexClientRole {
        if self
            .db
            .get_thread_capability_profile(local_tid)
            .ok()
            .flatten()
            .is_some_and(crate::context::CapabilityProfile::is_readonly_review)
        {
            CodexClientRole::ReadOnlyReview
        } else {
            CodexClientRole::Standard
        }
    }

    /// Role-scoped accessor for the live Codex client (`Standard` vs `ReadOnlyReview`).
    pub(super) fn codex_client_for_role(&self, role: CodexClientRole) -> Option<&CodexClient> {
        match role {
            CodexClientRole::Standard => self.codex_client.as_ref(),
            CodexClientRole::ReadOnlyReview => self.context_runtime.codex_review_client.as_ref(),
        }
    }

    /// Role-scoped accessor for the live connection generation (0 when disconnected).
    pub(super) fn live_generation_for_role(&self, role: CodexClientRole) -> u64 {
        self.codex_client_for_role(role)
            .map_or(0, CodexClient::connection_generation)
    }

    /// Returns `true` if a Codex client can be lazily started for `role`.
    pub(super) fn has_codex_factory_for_role(&self, role: CodexClientRole) -> bool {
        match role {
            CodexClientRole::Standard => self.codex_factory.is_some(),
            CodexClientRole::ReadOnlyReview => {
                self.context_runtime.codex_review_factory.is_some()
                    || !matches!(self.codex_mode, CoreCodexMode::Disabled)
            }
        }
    }

    /// Lazily ensures a Codex client for `role`, enforcing ALL Phase 1 fail-closed isolation gates
    /// for `CodexClientRole::ReadOnlyReview` (`R3-P0-01`):
    /// 1. Hardened launch (`-c mcp_servers={}`, `-c features.multi_agent=false`, control env stripped,
    ///    `P4D_DATA_DIR` redirected to empty isolated directory).
    /// 2. Registers OS `ProcessJob` with `review_process_guard` so inbound local control-pipe
    ///    connections from the review process tree receive immediate kernel peer-PID 403.
    /// 3. Pre-checks `mcpServerStatus/list`: MUST be supported and return empty list; otherwise
    ///    shuts down the review client and fails closed (`external_write_tools_unisolated`).
    pub(super) fn ensure_codex_client_for_role(
        &mut self,
        role: CodexClientRole,
    ) -> Result<&CodexClient, HarnessError> {
        match role {
            CodexClientRole::Standard => self.ensure_codex_client(),
            CodexClientRole::ReadOnlyReview => {
                if self.context_runtime.codex_review_client.is_none() {
                    let isolated_dir = self.context_data_dir().join("readonly-review-isolated");
                    let _ = std::fs::create_dir_all(&isolated_dir);
                    let mut client = if let Some(ref factory) = self.context_runtime.codex_review_factory {
                        factory()?
                    } else {
                        let base_cfg = match &self.codex_mode {
                            CoreCodexMode::Disabled => {
                                return Err(HarnessError::new(
                                    "readonly_isolation_unverified: 独立只读验收 Codex 适配器未启用（禁止回落普通客户端）",
                                ));
                            }
                            CoreCodexMode::AutoDiscover { override_path } => {
                                CodexLaunchConfig::discover(override_path.as_deref())?
                            }
                            CoreCodexMode::CustomLaunch(cfg) => cfg.clone(),
                        };
                        let hardened = CodexLaunchConfig::for_readonly_review(&base_cfg, &isolated_dir);
                        CodexClient::spawn(&hardened, None)?
                    };

                    // Register OS ProcessJob into the control-pipe kernel peer-PID guard BEFORE init.
                    if let Some(job) = client.job() {
                        self.context_runtime.review_process_guard.register_job(job);
                    }

                    if let Err(err) = client.initialize() {
                        let _ = client.shutdown(Duration::from_secs(2));
                        self.context_runtime.review_process_guard.clear_jobs();
                        return Err(err);
                    }

                    // Fail-closed external write-tool preflight gate (`mcpServerStatus/list` must be empty).
                    match client.mcp_server_status_list() {
                        Ok(servers) if servers.is_empty() => {}
                        Ok(servers) => {
                            let _ = client.shutdown(Duration::from_secs(2));
                            self.context_runtime.review_process_guard.clear_jobs();
                            return Err(HarnessError::new(format!(
                                "external_write_tools_unisolated: 独立只读验收实例仍存在 {} 个外部 MCP 服务，已 fail-closed 阻断启动",
                                servers.len()
                            )));
                        }
                        Err(err) => {
                            let _ = client.shutdown(Duration::from_secs(2));
                            self.context_runtime.review_process_guard.clear_jobs();
                            return Err(HarnessError::new(format!(
                                "external_write_tools_unisolated: 独立只读验收实例不支持或未能完成 mcpServerStatus/list 隔离探测（{}），已 fail-closed 阻断启动",
                                err.message
                            )));
                        }
                    }

                    self.context_runtime.codex_review_client = Some(client);
                    self.sample_and_emit_memory();
                }
                Ok(self
                    .context_runtime
                    .codex_review_client
                    .as_ref()
                    .expect("codex review client present"))
            }
        }
    }

    /// Cleanly shuts down ONLY the `CodexClientRole::ReadOnlyReview` client and clears its role-scoped
    /// state without disturbing the sibling `Standard` Codex client (`R3-P0-01`).
    pub(super) fn shutdown_codex_review(&mut self) {
        if let Some(mut client) = self.context_runtime.codex_review_client.take() {
            let generation = client.connection_generation();
            self.pending_turn_launches.cancel_generation(generation);
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(3));
            self.context_runtime
                .verified_strict_readonly_threads
                .retain(|(_, g)| *g != generation);
        }
        self.context_runtime.review_process_guard.clear_jobs();
        let review_native_ids: Vec<String> = self
            .context_runtime
            .attached_native_thread_meta
            .iter()
            .filter(|(_, (r, _))| *r == CodexClientRole::ReadOnlyReview)
            .map(|(nid, _)| nid.clone())
            .collect();
        for nid in review_native_ids {
            self.context_runtime.attached_native_thread_meta.remove(&nid);
            self.attached_native_threads.remove(&nid);
        }
        let review_local_tids: Vec<String> = self
            .context_runtime
            .active_turn_roles
            .iter()
            .filter(|(_, r)| **r == CodexClientRole::ReadOnlyReview)
            .map(|(tid, _)| tid.clone())
            .collect();
        self.context_runtime
            .pending_codex_compact_threads
            .retain(|_, (r, _)| *r != CodexClientRole::ReadOnlyReview);
        for tid in review_local_tids {
            self.context_runtime.active_turn_roles.remove(&tid);
            self.active_turns.remove(&tid);
            self.compacting_threads.remove(&tid);
            self.interrupting_turns.remove(&tid);
            self.active_background_tasks.remove(&tid);
            self.pending_codex_interrupts
                .retain(|p| p.thread_id != tid && p.client_role != CodexClientRole::ReadOnlyReview);
            self.cancelled_codex_turns.remove(&tid);
            self.codex_cancelled_unconfirmed_launches.remove(&tid);
            self.codex_hosted_threads.remove(&tid);
            self.clear_child_turn_activity(&tid);
        }
        let review_req_ids: Vec<String> = self
            .context_runtime
            .pending_server_request_roles
            .iter()
            .filter(|(_, r)| **r == CodexClientRole::ReadOnlyReview)
            .map(|(iid, _)| iid.clone())
            .collect();
        for iid in review_req_ids {
            self.context_runtime.pending_server_request_roles.remove(&iid);
            self.pending_server_requests.remove(&iid);
        }
    }

    /// Spawns a dedicated background worker to compute the end-of-review workspace content
    /// fingerprint (`10s / 64 MiB` bounded) without blocking `CoreWorker` or SQLite (`R3-P1-05`).
    pub(super) fn spawn_review_end_fingerprint_and_finalize(
        &mut self,
        verification: DelegationVerificationRecord,
        expected_frozen_turn_id: Option<String>,
        expected_frozen_connection_gen: Option<i64>,
    ) {
        let tx = self.async_result_tx.clone();
        let verification_id = verification.verification_id;
        let review_thread_id = verification.review_thread_id.unwrap_or_default();
        let cwd = PathBuf::from(&verification.execution_cwd);
        let handle = thread::Builder::new()
            .name("p4d-review-end-fp".to_string())
            .spawn(move || {
                let fp_res = crate::context::compute_workspace_content_fingerprint(
                    &cwd,
                    crate::context::WORKSPACE_FINGERPRINT_TIMEOUT,
                    crate::context::WORKSPACE_FINGERPRINT_MAX_BYTES,
                );
                let _ = tx.send(WorkerAsyncResult::ReviewEndFingerprintComputed {
                    verification_id,
                    review_thread_id,
                    expected_frozen_turn_id,
                    expected_frozen_connection_gen,
                    fingerprint_result: fp_res,
                });
            });
        if let Ok(h) = handle {
            self.codex_dispatch_workers.push(h);
        }
    }

    /// Reconciles the single-directory managed `p4d-delegation` skill on startup when enabled.
    pub(super) fn sync_managed_delegation_skill_if_enabled(&mut self) {
        if !self.context_runtime.enable_managed_skill_sync {
            self.context_runtime.managed_skill_active = false;
            return;
        }
        let Some(root) = self
            .context_runtime
            .managed_skill_root
            .clone()
            .or_else(default_managed_skill_root)
        else {
            self.context_runtime.managed_skill_active = false;
            return;
        };
        match ensure_managed_delegation_skill(&root) {
            Ok(status) => {
                self.context_runtime.managed_skill_active = status.is_managed_active();
            }
            Err(_) => {
                self.context_runtime.managed_skill_active = false;
            }
        }
    }

    /// Computes and persists a content-addressed frozen static prefix for `(local_tid, workspace_id, harness)`.
    ///
    /// Strictly includes ONLY immutable baseline sections (software framing <= 1024 B + project
    /// baseline conventions <= 2048 B + baseline worktree forbid framing <= 512 B). Mutable
    /// credential guides, pinned facts, and revocations are never placed here.
    pub(super) fn build_frozen_prefix_for_thread(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        harness: HarnessKind,
        now: i64,
    ) -> Result<FrozenPrefixRecord, String> {
        let project_conventions = self
            .db
            .get_project_context_profile(workspace_id)
            .ok()
            .flatten()
            .map(|p| p.conventions_text)
            .filter(|s| !s.trim().is_empty());
        let worktree_forbid_dirs = self.effective_worktree_forbid_dirs(local_tid, workspace_id);
        let rec = compute_canonical_prefix(&FrozenPrefixInput {
            harness,
            template_version: CONTEXT_TEMPLATE_VERSION,
            project_conventions,
            worktree_forbid_dirs,
        })
        .map_err(|err| err.to_string())?;
        self.db
            .upsert_prompt_prefix(&rec, now)
            .map_err(|err| err.to_string())?;
        Ok(rec)
    }

    /// Materializes a Pi `--append-system-prompt <file>` path from the computed frozen prefix.
    pub(super) fn materialize_frozen_prefix_file_for_pi(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        now: i64,
    ) -> Result<(FrozenPrefixRecord, PathBuf), String> {
        let rec = self.build_frozen_prefix_for_thread(local_tid, workspace_id, HarnessKind::Pi, now)?;
        let data_dir = self.context_data_dir();
        let path = materialize_pi_prefix_file(&data_dir, &rec.prefix_hash, &rec.content)
            .map_err(|err| format!("写入 Pi 静态前缀文件失败：{err}"))?;
        Ok((rec, path))
    }

    /// Reconciles and publishes the pre-published Pi context sidecar JSON by ALWAYS recomputing
    /// live `EffectiveContextSet.effective_digest` from SQLite (`R3-P1-02`).
    pub(super) fn reconcile_pi_sidecar_before_launch(
        &mut self,
        thread_id: &str,
        workspace_id: &str,
        native_session_id: Option<&str>,
        leaf_id: Option<&str>,
        now: i64,
    ) -> Option<(PathBuf, i64, Option<PathBuf>)> {
        if !self.context_runtime.enable_managed_pi_extension {
            return None;
        }
        // When launching a fresh Pi subprocess (no live client), allow recovery from an earlier
        // Step-0 disk write failure on a retired process instance.
        if !self.pi_clients.contains_key(thread_id) {
            self.context_runtime
                .pi_sidecar_disabled_threads
                .remove(thread_id);
        }
        if self
            .context_runtime
            .pi_sidecar_disabled_threads
            .contains(thread_id)
        {
            return None;
        }
        let data_dir = self.context_data_dir();
        let ext_path = ensure_managed_pi_guard_extension(&data_dir).ok()?;
        let state = self
            .db
            .ensure_thread_context_state(thread_id, now)
            .ok()?;
        let worktree_delta = self.effective_worktree_forbid_dirs(thread_id, workspace_id);
        let effective = self
            .db
            .compute_effective_context_set_for_thread(thread_id, worktree_delta)
            .ok()?;
        let sidecar_path = sidecar_path_for(&data_dir, thread_id, state.native_epoch);

        let rendered_block = match render_dynamic_context_block(&effective, MAX_PINNED_FACTS_BYTES) {
            FactBlockRenderOutcome::Rendered { text, .. } => text,
            FactBlockRenderOutcome::Empty => String::new(),
            FactBlockRenderOutcome::Overflow { .. } => String::new(),
        };

        // Always verify disk file AND DB `sidecar_synced_*` against LIVE recomputed effective_digest.
        let disk_fresh = read_pi_sidecar(&sidecar_path).is_some_and(|disk| {
            disk.schema_version == PI_SIDECAR_SCHEMA_VERSION
                && !disk.invalidated
                && disk.thread_id == thread_id
                && disk.native_epoch == state.native_epoch
                && disk.effective_digest == effective.effective_digest
                && state.sidecar_synced_digest.as_deref() == Some(effective.effective_digest.as_str())
                && state.sidecar_synced_epoch == Some(state.native_epoch)
                && (native_session_id.is_none()
                    || disk.native_session_id.as_deref() == native_session_id)
        });

        if !disk_fresh {
            if rendered_block.is_empty() {
                let _ = std::fs::remove_file(&sidecar_path);
                let _ = self.db.invalidate_pi_sidecar_state_in_db(thread_id, now);
            } else {
                let payload = PiContextSidecarPayload {
                    schema_version: PI_SIDECAR_SCHEMA_VERSION,
                    invalidated: false,
                    thread_id: thread_id.to_string(),
                    project_id: workspace_id.to_string(),
                    native_epoch: state.native_epoch,
                    native_session_id: native_session_id
                        .map(str::to_string)
                        .or_else(|| state.native_session_id.clone()),
                    branch_leaf_hint: leaf_id
                        .map(str::to_string)
                        .or_else(|| state.pi_last_leaf_id.clone()),
                    thread_facts_revision: effective.thread_facts_revision,
                    project_facts_revision: effective.project_facts_revision,
                    project_profile_revision: effective.project_profile_revision,
                    effective_digest: effective.effective_digest.clone(),
                    revoked_all: effective.revoked_all,
                    recovery_block: rendered_block,
                    updated_at_ms: now,
                };
                if publish_pi_sidecar_after_tx(&data_dir, &payload).is_ok() {
                    let _ = self.db.record_pi_sidecar_synced(
                        thread_id,
                        state.native_epoch,
                        payload.native_session_id.as_deref(),
                        &effective.effective_digest,
                        payload.branch_leaf_hint.as_deref(),
                        now,
                    );
                }
            }
        }

        Some((ext_path, state.native_epoch, Some(sidecar_path)))
    }

    /// Step 0 BEFORE SQLite revocation / project deletion commit (`R3-P1-02`, `R4-P1-01`):
    /// atomically invalidates the active Pi sidecar on disk. If disk invalidation fails while
    /// a live Pi subprocess exists, shuts down & reclaims that Pi subprocess immediately so
    /// the zero-IPC extension can NEVER project revoked facts from a stale file!
    pub(super) fn invalidate_active_pi_sidecar_step0(
        &mut self,
        thread_id: &str,
        project_id: &str,
        now: i64,
    ) {
        let Ok(Some(state)) = self.db.get_thread_context_state(thread_id) else {
            return;
        };
        let data_dir = self.context_data_dir();
        let path = sidecar_path_for(&data_dir, thread_id, state.native_epoch);
        if !path.exists() && !self.pi_clients.contains_key(thread_id) {
            return;
        }
        if invalidate_pi_sidecar_before_tx(
            &data_dir,
            thread_id,
            project_id,
            state.native_epoch,
            now,
        )
        .is_err()
        {
            self.context_runtime
                .pi_sidecar_disabled_threads
                .insert(thread_id.to_string());
            if self.pi_clients.contains_key(thread_id) {
                self.shutdown_pi_session_for_relay(thread_id, now);
            }
        }
    }

    /// Step 0 BEFORE project-scoped revocation/profile update commits (`WO-160`, P1-3):
    /// invalidates disk sidecars for every Pi thread belonging to `project_id` and returns their
    /// thread IDs so Step 2 can refresh any live Pi sessions after SQLite commits.
    pub(super) fn invalidate_pi_sidecars_for_project_step0(
        &mut self,
        project_id: &str,
        now: i64,
    ) -> Vec<String> {
        let threads = self
            .db
            .list_threads_for_workspace(project_id)
            .unwrap_or_default();
        let mut pi_tids = Vec::new();
        for (tid, harness, _) in threads {
            if harness == HarnessKind::Pi {
                self.invalidate_active_pi_sidecar_step0(&tid, project_id, now);
                pi_tids.push(tid);
            }
        }
        pi_tids
    }

    /// Step 2 AFTER SQLite commit (`WO-160`, P1-3): refreshes sidecars for any still-running Pi
    /// sessions in `thread_ids` using the newly committed DB state (cold threads keep their
    /// `invalidated: true` sidecar on disk until next launch).
    pub(super) fn refresh_live_pi_sidecars_after_tx(
        &mut self,
        thread_ids: &[String],
        project_id: &str,
        now: i64,
    ) {
        for tid in thread_ids {
            if self.pi_clients.contains_key(tid)
                && !self
                    .context_runtime
                    .pi_sidecar_disabled_threads
                    .contains(tid)
            {
                let _ = self.reconcile_pi_sidecar_before_launch(tid, project_id, None, None, now);
            }
        }
    }

    /// Pre-persistence budget preflight (`WO-160`, §3.4(1), P2-2): verifies active pinned facts +
    /// dynamic policy fit within `MAX_PINNED_FACTS_BYTES` (4096 B) and, when committing a cross-
    /// harness handoff, verifies Band 0 fits the target context window BEFORE writing a
    /// `UserMessage` or `thread_handoffs` edge to SQLite.
    pub(super) fn preflight_context_budget_before_persist(
        &self,
        workspace_id: &str,
        thread_id: Option<&str>,
        raw_content: &str,
        handoff_body_and_window: Option<(&str, Option<u64>)>,
    ) -> Result<(), String> {
        if raw_content.trim().starts_with('/') {
            return Ok(());
        }
        let effective_set = match thread_id {
            Some(tid) => {
                let worktree_delta = self.effective_worktree_forbid_dirs(tid, workspace_id);
                self.db
                    .compute_effective_context_set_for_thread(tid, worktree_delta)
                    .map_err(|err| format!("计算会话有效上下文集合失败：{err}"))?
            }
            None => self
                .db
                .compute_project_preflight_context_set(workspace_id)
                .map_err(|err| format!("计算项目有效上下文集合失败：{err}"))?,
        };
        let dynamic_block_opt =
            match render_dynamic_context_block(&effective_set, MAX_PINNED_FACTS_BYTES) {
                FactBlockRenderOutcome::Empty => None,
                FactBlockRenderOutcome::Rendered { text, .. } => Some(text),
                FactBlockRenderOutcome::Overflow {
                    actual_bytes,
                    max_bytes,
                    over_by_bytes,
                } => {
                    return Err(format!(
                        "固定事实与动态策略渲染总字节（{actual_bytes} B）超出 {max_bytes} B 上限（超出 {over_by_bytes} B），已拒绝静默裁剪，请先精简或撤销部分固定事实"
                    ));
                }
            };
        if let Some((non_fact_body, target_window_tokens)) = handoff_body_and_window {
            let _ = combine_handoff_band0_and_non_fact_body(
                dynamic_block_opt.as_deref(),
                non_fact_body,
                target_window_tokens,
            )?;
        }
        Ok(())
    }

    /// Final send-point envelope assembly + receipt staging (`state = 'staged'`) called strictly
    /// right before each engine's external transport write (`CodexThreadPrepared -> spawn_codex_turn_start`,
    /// `dispatch_pi_prompt`, `dispatch_agy_prompt`).
    ///
    /// Hard invariants:
    /// - Never injects into slash commands (e.g. `/compact`) or concurrent mid-turn `steer`.
    /// - Never truncates active pinned facts; returns `Err` on > 4096 B overflow or Band 0 > window.
    /// - Recomputes live `EffectiveContextSet` right before wire send so revocations during
    ///   reclaim queues or Codex async `thread/start` take effect immediately (`T-11`, `T-21`).
    /// - Supports deterministic crash recovery of persisted `staged` handoffs (`R3-P1-04`, `R4-P1-03`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_final_wire_payload_and_stage_receipt(
        &mut self,
        thread: &ThreadSummary,
        raw_user_content: &str,
        native_session_id: Option<&str>,
        connection_generation: Option<i64>,
        now: i64,
    ) -> Result<PreparedWirePayload, String> {
        // Slash commands (e.g. `/compact`) must stay 100% clean (`T-03`).
        let trimmed = raw_user_content.trim();
        if trimmed.starts_with('/') {
            return Ok(PreparedWirePayload {
                wire_content: raw_user_content.to_string(),
                staged_receipt: None,
                recovered_images: None,
            });
        }

        let state = self
            .db
            .ensure_thread_context_state(&thread.id, now)
            .map_err(|err| format!("读取会话上下文状态失败：{err}"))?;

        // Check in-memory carrier first, then crash-recovered persisted `staged` handoff carrier.
        // WO-160 (R2-P1-03): Re-hydrate `pending_handoff_carriers` upon cold DB recovery so an
        // explicit pre-accept rejection retains the carrier in memory alongside the atomically
        // restaged DB `staged` receipt.
        let mem_carrier = self
            .context_runtime
            .pending_handoff_carriers
            .get(&thread.id)
            .cloned();
        let effective_carrier: Option<PendingHandoffCarrier> = match mem_carrier {
            Some(c) => Some(c),
            None => self
                .db
                .get_pending_staged_handoff_carrier(&thread.id)
                .ok()
                .flatten()
                .map(|persisted| {
                    let carrier = PendingHandoffCarrier {
                        edge_id: persisted.edge_id,
                        non_fact_body: persisted.non_fact_body,
                        target_window_tokens: persisted.target_window_tokens,
                        replay_user_input: persisted.replay_user_input,
                        initial_receipt_id: Some(persisted.staged_receipt_id),
                        initial_effective_digest: Some(persisted.initial_effective_digest),
                    };
                    self.context_runtime
                        .pending_handoff_carriers
                        .insert(thread.id.clone(), carrier.clone());
                    carrier
                }),
        };

        // R4-P1-03: If recovering a RateLimitRetry handoff with persisted original business input,
        // verify SHA-256 and attachment file existence before sending (never send a partial task).
        let mut effective_user_body = raw_user_content.to_string();
        let mut recovered_images: Option<Vec<ImageAttachment>> = None;
        if let Some(ref carrier) = effective_carrier
            && let Some(ref replay) = carrier.replay_user_input
        {
            let actual_sha = sha256_hex(replay.user_content.as_bytes());
            if !actual_sha.eq_ignore_ascii_case(&replay.user_content_sha256) {
                return Err(
                    "限流重试崩溃恢复校验失败：原始业务消息摘要已漂移，已拒绝静默发送残缺任务"
                        .to_string(),
                );
            }
            for img in &replay.images {
                let abs = self.db.attachments_dir().join(&img.rel_path);
                if !abs.is_file() {
                    return Err(format!(
                        "限流重试崩溃恢复校验失败：原始图片附件 '{}' 已不存在，已拒绝静默发送残缺任务",
                        img.display_name()
                    ));
                }
            }
            let original_prompt =
                crate::delegation::tools::format_prompt_with_references_and_annotations(
                    &replay.user_content,
                    &replay.references,
                    &replay.annotations,
                );
            let incoming_trimmed = effective_user_body.trim();
            let original_trimmed = original_prompt.trim();
            if incoming_trimmed.is_empty() {
                effective_user_body = original_prompt;
            } else if incoming_trimmed != original_trimmed
                && !incoming_trimmed.contains(original_trimmed)
            {
                effective_user_body = format!(
                    "[原始待重试任务]\n{original_prompt}\n\n[用户恢复补充说明]\n{incoming_trimmed}"
                );
            }
            if !replay.images.is_empty() {
                recovered_images = Some(replay.images.clone());
            }
        }

        // Compute dynamic worktree forbid delta for ACP harnesses (no static prefix) or changed policy.
        let worktree_delta = if thread.harness.is_acp() {
            self.effective_worktree_forbid_dirs(&thread.id, &thread.workspace_id)
        } else {
            let prof_rev = self
                .db
                .get_project_context_profile(&thread.workspace_id)
                .ok()
                .flatten()
                .map_or(0, |p| p.combined_profile_revision());
            if prof_rev > state.delivered_project_profile_revision {
                self.effective_worktree_forbid_dirs(&thread.id, &thread.workspace_id)
            } else {
                Vec::new()
            }
        };

        let effective_set = self
            .db
            .compute_effective_context_set_for_thread(&thread.id, worktree_delta)
            .map_err(|err| format!("计算会话有效上下文集合失败：{err}"))?;

        let dynamic_block_opt = match render_dynamic_context_block(&effective_set, MAX_PINNED_FACTS_BYTES) {
            FactBlockRenderOutcome::Empty => None,
            FactBlockRenderOutcome::Rendered { text, .. } => Some(text),
            FactBlockRenderOutcome::Overflow {
                actual_bytes,
                max_bytes,
                over_by_bytes,
            } => {
                return Err(format!(
                    "固定事实与动态策略渲染总字节（{actual_bytes} B）超出 {max_bytes} B 上限（超出 {over_by_bytes} B），已拒绝静默裁剪，请先精简或撤销部分固定事实"
                ));
            }
        };

        // Determine if ACP harness requires its one-shot concise first-turn bootstrap (`<= 260 B`).
        // Never inject an optional text bootstrap into a pure image-only turn (no text body and
        // no pending handoff/relay/facts) so image-only ACP payloads omit empty text blocks.
        let needs_agy_bootstrap = thread.harness.is_acp()
            && !effective_user_body.trim().is_empty()
            && (state.agy_bootstrap_delivered_epoch != Some(state.native_epoch)
                || state.agy_bootstrap_delivered_generation != Some(state.compaction_generation));

        // Determine if dynamic context set needs delivery (changed, compacted, pending, or opaque conservative).
        let needs_dynamic_delivery = dynamic_block_opt.is_some()
            && (state.delivery_status != ContextDeliveryStatus::Synced
                || state.delivered_effective_digest.as_deref()
                    != Some(effective_set.effective_digest.as_str())
                || state.delivered_facts_revision != effective_set.thread_facts_revision
                || state.delivered_project_facts_revision != effective_set.project_facts_revision
                || state.delivered_project_profile_revision != effective_set.project_profile_revision
                || state.observability_mode == ContextObservabilityMode::OpaqueConservative);

        let mut managed_sections: Vec<String> = Vec::new();
        let mut channel = "turn_prompt".to_string();
        let mut handoff_edge_id: Option<String> = None;
        let mut reuse_initial_receipt_id: Option<String> = None;
        let mut clears_relay_excerpt = false;
        let mut request_ref: Option<String> = None;

        if needs_agy_bootstrap {
            let hint = if self.context_runtime.managed_skill_active {
                AGY_FIRST_TURN_BOOTSTRAP_WITH_SKILL
            } else {
                AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL
            };
            managed_sections.push(hint.to_string());
        }

        if let Some(carrier) = effective_carrier {
            channel = "handoff_bundle".to_string();
            handoff_edge_id = Some(carrier.edge_id.clone());
            request_ref = Some(carrier.edge_id.clone());
            // P2-4 / T-11: Reuse the initial staged handoff receipt when the fact-set digest did
            // not change; supersede it and stage a fresh receipt when facts changed in flight.
            if let Some(ref init_rid) = carrier.initial_receipt_id {
                if carrier.initial_effective_digest.as_deref()
                    == Some(effective_set.effective_digest.as_str())
                {
                    reuse_initial_receipt_id = Some(init_rid.clone());
                } else {
                    let _ = self.db.mark_fact_delivery_receipt_superseded(init_rid, now);
                }
            }
            let combined = combine_handoff_band0_and_non_fact_body(
                dynamic_block_opt.as_deref(),
                &carrier.non_fact_body,
                carrier.target_window_tokens,
            )?;
            managed_sections.push(combined);
        } else if let Some(ref relay_excerpt) = state.pending_relay_excerpt
            && state.pending_relay_epoch == Some(state.native_epoch)
        {
            channel = "seamless_relay".to_string();
            clears_relay_excerpt = true;
            // Re-validate pending relay excerpt: if project was deleted while waiting, strip old
            // project workspace section before combining with fresh Band 0 (`T-26`).
            let cleaned_excerpt = if effective_set.project_deleted_notice {
                strip_deleted_project_lines_from_relay_excerpt(relay_excerpt)
            } else {
                relay_excerpt.clone()
            };
            let combined = combine_handoff_band0_and_non_fact_body(
                dynamic_block_opt.as_deref(),
                &cleaned_excerpt,
                thread.turn_metrics.context_window_tokens,
            )?;
            managed_sections.push(combined);
        } else if needs_dynamic_delivery
            && let Some(dyn_block) = dynamic_block_opt
        {
            managed_sections.push(dyn_block);
        }

        if managed_sections.is_empty() {
            return Ok(PreparedWirePayload {
                wire_content: effective_user_body,
                staged_receipt: None,
                recovered_images,
            });
        }

        let managed_body = managed_sections.join("\n\n");
        let attempt_id = format!(
            "att-{}-{}",
            now,
            WORKER_UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let payload_sha256 = sha256_hex(managed_body.as_bytes());
        let resolved_native_sid = native_session_id
            .map(str::to_string)
            .or_else(|| state.native_session_id.clone());
        let reused = if let Some(ref init_rid) = reuse_initial_receipt_id {
            self.db
                .update_staged_fact_delivery_receipt_for_send(
                    init_rid,
                    resolved_native_sid.as_deref(),
                    &attempt_id,
                    connection_generation,
                    &payload_sha256,
                    managed_body.len(),
                    now,
                )
                .map_err(|err| format!("更新接力初始投递回执失败：{err}"))?
        } else {
            None
        };
        let staged = match reused {
            Some(rec) => rec,
            None => self
                .db
                .stage_fact_delivery_receipt(
                    &StageFactReceiptParams {
                        receipt_id: None,
                        thread_id: thread.id.clone(),
                        native_epoch: state.native_epoch,
                        native_session_id: resolved_native_sid,
                        attempt_id: attempt_id.clone(),
                        connection_generation,
                        compaction_generation: state.compaction_generation,
                        thread_facts_revision: effective_set.thread_facts_revision,
                        project_facts_revision: effective_set.project_facts_revision,
                        project_profile_revision: effective_set.project_profile_revision,
                        effective_digest: effective_set.effective_digest.clone(),
                        fact_ids: effective_set.active_fact_ids(),
                        payload_sha256,
                        payload_bytes: managed_body.len(),
                        channel: channel.clone(),
                        request_ref,
                    },
                    now,
                )
                .map_err(|err| format!("暂存固定事实投递回执失败：{err}"))?,
        };

        let wire_content = wrap_wire_user_prompt(
            &EnvelopeMeta {
                version: CONTEXT_TEMPLATE_VERSION,
                receipt_id: staged.receipt_id.clone(),
                channel,
            },
            &managed_body,
            &effective_user_body,
        );

        let inflight = InFlightFactReceipt {
            receipt_id: staged.receipt_id,
            attempt_id,
            connection_generation,
            agy_bootstrap_included: needs_agy_bootstrap,
            handoff_edge_id,
            clears_relay_excerpt,
            agy_client_instance_id: None,
            agy_initial_request_id: None,
            agy_concurrent_steer_seen: false,
        };

        Ok(PreparedWirePayload {
            wire_content,
            staged_receipt: Some(inflight),
            recovered_images,
        })
    }

    /// Strict write-before-wire persistence barrier (`R3-P1-03`, `P1-01`): atomically promotes
    /// `staged -> dispatched` (verifying `attempt_id`) right BEFORE writing the request frame
    /// onto the external engine transport. Returns `Err` and blocks wire send unless exactly 1 row
    /// was transitioned in SQLite.
    pub(super) fn mark_receipt_dispatched_before_wire(
        &mut self,
        thread_id: &str,
        receipt: Option<InFlightFactReceipt>,
        native_session_id: Option<&str>,
        connection_generation: Option<i64>,
        request_ref: Option<&str>,
        now: i64,
    ) -> Result<(), String> {
        let Some(mut rec) = receipt else {
            return Ok(());
        };
        if connection_generation.is_some() {
            rec.connection_generation = connection_generation;
        }
        match self.db.mark_fact_delivery_receipt_dispatched_for_attempt(
            &rec.receipt_id,
            &rec.attempt_id,
            native_session_id,
            rec.connection_generation,
            request_ref,
            now,
        ) {
            Ok(true) => {
                self.context_runtime
                    .in_flight_receipts
                    .insert(thread_id.to_string(), rec);
                Ok(())
            }
            Ok(false) => Err(format!(
                "回执写线前屏障拒绝派发：receipt '{}' (attempt '{}') 已不在 staged 状态，已阻止外发",
                rec.receipt_id, rec.attempt_id
            )),
            Err(err) => Err(format!(
                "回执写线前持久化失败（{}），已阻止外发：{}",
                rec.receipt_id, err
            )),
        }
    }

    /// Binds an in-flight Agy receipt to the owning ACP client instance and initial `request_id`
    /// after local enqueue, WITHOUT prematurely confirming server-side acceptance (`WO-160` P1-02).
    pub(super) fn bind_in_flight_agy_prompt_identity(
        &mut self,
        thread_id: &str,
        client_instance_id: &str,
        request_id: i64,
        now: i64,
    ) {
        if let Some(rec) = self.context_runtime.in_flight_receipts.get_mut(thread_id) {
            rec.agy_client_instance_id = Some(client_instance_id.to_string());
            rec.agy_initial_request_id = Some(request_id);
            let req_ref = format!("{client_instance_id}:{request_id}");
            let _ = self
                .db
                .bind_fact_receipt_request_ref(&rec.receipt_id, &req_ref, now);
        }
    }

    /// Confirms an in-flight Agy receipt ONLY when both the live ACP client instance and initial
    /// `request_id` match (`WO-160` P1-02). A concurrent steer completion (`request_id != initial`)
    /// is strictly ignored and can NEVER confirm the initial receipt.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn confirm_agy_in_flight_receipt_if_matching(
        &mut self,
        thread_id: &str,
        workspace_id: &str,
        live_client_instance_id: Option<&str>,
        expected_request_id: Option<i64>,
        native_session_id: Option<&str>,
        native_message_id: Option<&str>,
        now: i64,
    ) -> bool {
        let matches = self
            .context_runtime
            .in_flight_receipts
            .get(thread_id)
            .is_some_and(|rec| {
                let instance_ok = match (rec.agy_client_instance_id.as_deref(), live_client_instance_id) {
                    (Some(expected), Some(actual)) => expected == actual,
                    _ => false,
                };
                let req_ok = match expected_request_id {
                    Some(req_id) => rec.agy_initial_request_id == Some(req_id),
                    None => rec.agy_initial_request_id.is_some(),
                };
                instance_ok && req_ok
            });
        if !matches {
            return false;
        }
        let initial_req_id = self
            .context_runtime
            .in_flight_receipts
            .get(thread_id)
            .and_then(|r| r.agy_initial_request_id)
            .or(expected_request_id)
            .unwrap_or(0);
        self.confirm_in_flight_receipt_on_accept(
            thread_id,
            workspace_id,
            None,
            native_session_id,
            native_message_id,
            now,
        );
        if let Some(sid) = native_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let acceptance = NativeAcceptanceEvidence::Agy {
                session_id: sid.to_string(),
                prompt_rpc_id: initial_req_id,
            };
            self.complete_in_flight_watch_wake_delivered(thread_id, &acceptance, now);
            self.record_delegation_accepted_for_child(thread_id, acceptance, now);
        }
        true
    }

    /// Periodically times out stuck Codex `thread/compact/start` waits whose server never sent
    /// `thread/compacted` or `contextCompaction`, clearing `auto_compacting` and resuming queued
    /// mailbox & watch delivery (`WO-160` P1-07).
    pub(super) fn poll_timed_out_codex_compactions(&mut self, now: i64) {
        let timeout = self.context_runtime.codex_compact_timeout;
        let timed_out: Vec<String> = self
            .context_runtime
            .pending_codex_compact_threads
            .iter()
            .filter(|(_, (_, started_at))| started_at.elapsed() >= timeout)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in timed_out {
            self.context_runtime
                .pending_codex_compact_threads
                .remove(&tid);
            self.compacting_threads.remove(&tid);
            self.on_long_session_compaction_finished(&tid, false, now);
            self.persist_and_emit_notice(
                &tid,
                "codex-compact-timeout",
                "Codex 原生压缩等待超时，已退出压缩态并恢复待发消息投递。".to_string(),
                now,
            );
            self.drain_thread_mailbox_on_idle(&tid, now);
            self.drain_pending_watches_for_parent(&tid, now);
        }
    }

    /// Confirms an in-flight Agy receipt upon real server-side ACP streaming output ONLY when no
    /// concurrent steer has ever entered this turn (`!agy_concurrent_steer_seen && in_flight_prompt_ids.len() == 1`)
    /// and the live client instance matches (`WO-160` P1-02).
    pub(super) fn confirm_agy_in_flight_receipt_on_sole_stream_evidence(
        &mut self,
        thread_id: &str,
        session_id: &str,
        now: i64,
    ) {
        let Some(rec) = self.context_runtime.in_flight_receipts.get(thread_id) else {
            return;
        };
        if rec.agy_concurrent_steer_seen {
            return;
        }
        let Some(initial_req_id) = rec.agy_initial_request_id else {
            return;
        };
        let is_sole_active = self.active_agy_turns.get(thread_id).is_some_and(|turn| {
            turn.in_flight_prompt_ids.len() == 1 && turn.in_flight_prompt_ids.contains(&initial_req_id)
        });
        if !is_sole_active {
            return;
        }
        let live_instance_id = self
            .agy_clients
            .get(thread_id)
            .map(|c| c.client_instance_id().to_string());
        let workspace_id = self
            .db
            .get_thread_metadata(thread_id, now)
            .ok()
            .flatten()
            .map(|m| m.workspace_id)
            .unwrap_or_default();
        if workspace_id.is_empty() {
            return;
        }
        let sid = (!session_id.trim().is_empty())
            .then_some(session_id)
            .or_else(|| self.agy_session_ids.get(thread_id).map(String::as_str));
        let sid_owned = sid.map(str::to_string);
        let _ = self.confirm_agy_in_flight_receipt_if_matching(
            thread_id,
            &workspace_id,
            live_instance_id.as_deref(),
            Some(initial_req_id),
            sid_owned.as_deref(),
            None,
            now,
        );
    }

    /// Settles an in-flight Agy receipt on `PromptCompleted` error/cancel strictly when
    /// `(live_client_instance_id, request_id)` matches the initial staged prompt (`WO-160` P1-02,
    /// R2-P1-03, R3-P1-01).
    ///
    /// - `ExplicitRejection`: marks receipt `failed` and atomically restages a fresh `staged`
    ///   `handoff_bundle` receipt so retries & crash recovery preserve `non_fact_body` and
    ///   `replay_user_input`.
    /// - `ExplicitCancel`: marks receipt `failed`, clears persisted `thread_handoffs` pending
    ///   carrier & memory carrier, and NEVER creates a new `staged` receipt.
    /// - `UnknownAcceptance`: marks receipt `unknown` and drops `pending_handoff_carriers` so no
    ///   blind auto-resend can occur.
    pub(super) fn settle_agy_in_flight_receipt_on_prompt_error(
        &mut self,
        thread_id: &str,
        live_client_instance_id: Option<&str>,
        request_id: i64,
        kind: InFlightReceiptSettlementKind,
        now: i64,
    ) -> bool {
        let matches = self
            .context_runtime
            .in_flight_receipts
            .get(thread_id)
            .is_some_and(|rec| {
                let instance_ok = match (rec.agy_client_instance_id.as_deref(), live_client_instance_id) {
                    (Some(expected), Some(actual)) => expected == actual,
                    (None, _) => true,
                    _ => false,
                };
                instance_ok && rec.agy_initial_request_id == Some(request_id)
            });
        if !matches {
            return false;
        }
        self.settle_in_flight_receipt_with_kind(thread_id, kind, now);
        true
    }

    /// Reconciles a persisted startup `unknown` receipt for `thread_id` once native readback or
    /// explicit manual disposal completes (`WO-160` P1-03). Returns `true` if a pending unknown
    /// receipt existed and was settled.
    pub(super) fn reconcile_pending_unknown_receipt_for_thread(
        &mut self,
        thread_id: &str,
        was_accepted: bool,
        now: i64,
    ) -> bool {
        let Some(rec) = self
            .context_runtime
            .pending_unknown_receipts
            .remove(thread_id)
        else {
            return false;
        };
        let _ = self
            .db
            .reconcile_unknown_fact_receipt(&rec.receipt_id, was_accepted, now);
        if was_accepted {
            self.context_runtime.pending_handoff_carriers.remove(thread_id);
            if let Ok(Some(persisted)) = self.db.get_pending_staged_handoff_carrier(thread_id) {
                let _ = self
                    .db
                    .clear_thread_handoff_pending_carrier(&persisted.edge_id);
            }
            let _ = self.db.clear_pending_relay_excerpt(thread_id, now);
        }
        true
    }

    /// Startup reconciliation entry point for persisted `state = 'unknown'` fact delivery receipts
    /// (`WO-160` P1-03): rebuilds native read-only reconciliation tasks across Codex / Pi / Agy,
    /// settles receipt + delegation + Watch + Schedule when native evidence is conclusive, and
    /// retains actionable manual disposal (`DisconnectCheckPending` / `DisconnectRetryPrompt`)
    /// with ZERO automatic resend when confirmation is impossible.
    pub(super) fn reconcile_startup_unknown_receipts(
        &mut self,
        receipts: Vec<FactDeliveryReceiptRecord>,
        now: i64,
    ) {
        for rec in receipts {
            let Ok(Some(meta)) = self.db.get_thread_metadata(&rec.thread_id, now) else {
                continue;
            };
            self.context_runtime
                .pending_unknown_receipts
                .insert(rec.thread_id.clone(), rec.clone());

            let last_user_prompt = self
                .db
                .load_transcript_tail(&rec.thread_id, 20)
                .ok()
                .and_then(|page| {
                    page.items.into_iter().rev().find_map(|item| match item.item {
                        TranscriptItem::UserMessage { content, .. }
                            if !content.trim().is_empty() =>
                        {
                            Some(content)
                        }
                        _ => None,
                    })
                })
                .unwrap_or_default();

            match meta.harness {
                HarnessKind::Codex => {
                    let native_sid = rec
                        .native_session_id
                        .clone()
                        .or_else(|| meta.native_session_id.clone())
                        .unwrap_or_default();
                    let reason = format!(
                        "启动恢复未确认回执（receipt={}），需只读核对 Codex 原生记录",
                        rec.receipt_id
                    );
                    let check = PendingDisconnectCheck {
                        thread_id: rec.thread_id.clone(),
                        native_session_id: native_sid.clone(),
                        prompt_text: last_user_prompt.clone(),
                        image_sha256s: Vec::new(),
                        images: Vec::new(),
                        expected_turn_id: rec.request_ref.clone(),
                        prior_turn_id: None,
                        model_id: meta.model_id.clone(),
                        thinking_level: meta.thinking_level,
                        disconnect_reason: reason.clone(),
                    };
                    self.pending_disconnect_checks
                        .insert(rec.thread_id.clone(), check.clone());
                    self.emit(CoreEvent::DisconnectCheckPending {
                        thread_id: rec.thread_id.clone(),
                        native_session_id: native_sid.clone(),
                        prompt_text: check.display_prompt(),
                        expected_turn_id: check.expected_turn_id.clone(),
                        reason,
                    });
                    if !native_sid.trim().is_empty()
                        && let Ok(role) = self.try_codex_role_for_thread(&rec.thread_id)
                        && self.has_codex_factory_for_role(role)
                    {
                        self.handle_check_disconnect_recovery(rec.thread_id.clone(), now);
                    } else {
                        self.persist_and_emit_notice(
                            &rec.thread_id,
                            "startup-unknown-unconfirmed",
                            format!(
                                "检测到重启前未确认回执（receipt={}），当前无法只读核对 Codex 原生记录；已禁止自动重发，请手动点击「核对并恢复」或「放弃」。",
                                rec.receipt_id
                            ),
                            now,
                        );
                    }
                }
                HarnessKind::Pi
                | HarnessKind::Agy
                | HarnessKind::OpenCode
                | HarnessKind::QwenCode
                | HarnessKind::Kilo
                | HarnessKind::Omp
                | HarnessKind::Cline => {
                    let settled = self.reconcile_non_codex_unknown_receipt_from_native_files(
                        &meta,
                        &rec,
                        &last_user_prompt,
                        now,
                    );
                    if !settled {
                        let native_sid = rec
                            .native_session_id
                            .clone()
                            .or_else(|| meta.native_session_id.clone())
                            .unwrap_or_default();
                        let reason = format!(
                            "启动恢复未确认回执（receipt={}），原生记录中暂未找到受理证据；已禁止自动重发，请手动核对或放弃",
                            rec.receipt_id
                        );
                        let check = PendingDisconnectCheck {
                            thread_id: rec.thread_id.clone(),
                            native_session_id: native_sid.clone(),
                            prompt_text: last_user_prompt,
                            image_sha256s: Vec::new(),
                            images: Vec::new(),
                            expected_turn_id: rec.request_ref.clone(),
                            prior_turn_id: None,
                            model_id: meta.model_id.clone(),
                            thinking_level: meta.thinking_level,
                            disconnect_reason: reason.clone(),
                        };
                        self.pending_disconnect_checks
                            .insert(rec.thread_id.clone(), check.clone());
                        self.persist_and_emit_notice(
                            &rec.thread_id,
                            "startup-unknown-unconfirmed",
                            reason.clone(),
                            now,
                        );
                        self.emit(CoreEvent::DisconnectCheckPending {
                            thread_id: rec.thread_id.clone(),
                            native_session_id: native_sid,
                            prompt_text: check.display_prompt(),
                            expected_turn_id: check.expected_turn_id,
                            reason,
                        });
                    }
                }
            }
        }
    }

    /// Performs structured read-only native JSONL inspection for Pi (`native_session_file`) or
    /// Agy (`brain/<sid>/.system_generated/logs/transcript[_full].jsonl`) to prove whether a
    /// persisted `unknown` receipt reached the engine before crash AND strictly verify its
    /// within-turn terminal outcome (`WO-160` P1-03, R2-P1-05).
    ///
    /// Returns `true` iff positive acceptance evidence for `rec.receipt_id` was found inside a
    /// structured user entry and all linked records were settled without misclassifying
    /// intermediate steps, error/aborted turns, or later turns as `Succeeded`.
    pub(super) fn reconcile_non_codex_unknown_receipt_from_native_files(
        &mut self,
        meta: &ThreadSummary,
        rec: &FactDeliveryReceiptRecord,
        _last_user_prompt: &str,
        now: i64,
    ) -> bool {
        let (turn_outcome, evidence) = match meta.harness {
            HarnessKind::Pi => {
                let Some(session_file) = self
                    .db
                    .get_thread_native_session_file(&meta.id)
                    .ok()
                    .flatten()
                else {
                    return false;
                };
                let Ok(raw) = std::fs::read_to_string(&session_file) else {
                    return false;
                };
                let Some(parsed_outcome) = parse_pi_jsonl_turn_outcome(&raw, &rec.receipt_id)
                else {
                    return false;
                };
                let sid = rec
                    .native_session_id
                    .clone()
                    .or_else(|| meta.native_session_id.clone())
                    .unwrap_or_else(|| "pi-session".to_string());
                (
                    parsed_outcome,
                    NativeAcceptanceEvidence::Pi {
                        session_id: sid,
                        session_file,
                        rpc_command_id: rec.request_ref.clone(),
                    },
                )
            }
            HarnessKind::Agy => {
                let Some(sid) = rec
                    .native_session_id
                    .clone()
                    .or_else(|| meta.native_session_id.clone())
                    .filter(|s| !s.trim().is_empty())
                else {
                    return false;
                };
                let base_home = self.agy_native_home.clone().or_else(|| {
                    #[cfg(windows)]
                    {
                        std::env::var_os("USERPROFILE")
                            .map(PathBuf::from)
                            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                    }
                    #[cfg(not(windows))]
                    {
                        std::env::var_os("HOME")
                            .or_else(|| std::env::var_os("USERPROFILE"))
                            .map(PathBuf::from)
                    }
                });
                let Some(home) = base_home else {
                    return false;
                };
                let logs_dir = home
                    .join(".gemini")
                    .join("antigravity-cli")
                    .join("brain")
                    .join(&sid)
                    .join(".system_generated")
                    .join("logs");
                let raw = std::fs::read_to_string(logs_dir.join("transcript_full.jsonl"))
                    .or_else(|_| std::fs::read_to_string(logs_dir.join("transcript.jsonl")));
                let Ok(raw) = raw else {
                    return false;
                };
                let native_status = self.agy_native_reader.read_conversation_status(&sid);
                let Some(parsed_outcome) = parse_agy_jsonl_turn_outcome(
                    &raw,
                    &rec.receipt_id,
                    Some(&sid),
                    native_status,
                ) else {
                    return false;
                };
                let prompt_rpc_id = rec
                    .request_ref
                    .as_deref()
                    .and_then(|r| r.rsplit(':').next())
                    .and_then(|num| num.parse::<i64>().ok())
                    .filter(|&n| n > 0)
                    .unwrap_or(1);
                (
                    parsed_outcome,
                    NativeAcceptanceEvidence::Agy {
                        session_id: sid,
                        prompt_rpc_id,
                    },
                )
            }
            HarnessKind::Codex
            | HarnessKind::OpenCode
            | HarnessKind::QwenCode
            | HarnessKind::Kilo
            | HarnessKind::Omp
            | HarnessKind::Cline => return false,
        };

        self.pending_disconnect_checks.remove(&meta.id);
        self.pending_disconnect_retries.remove(&meta.id);
        let _ = self.reconcile_pending_unknown_receipt_for_thread(&meta.id, true, now);
        let (del_phase, watch_outcome, final_state, reason_opt, is_non_success) = match turn_outcome
        {
            NativeTurnReconcileOutcome::Succeeded => (
                DelegationPhase::Succeeded,
                WatchTerminalOutcome::Succeeded,
                ThreadRunState::Completed,
                None,
                false,
            ),
            NativeTurnReconcileOutcome::Failed(err_msg) => (
                DelegationPhase::Failed,
                WatchTerminalOutcome::Failed,
                ThreadRunState::Idle,
                Some(err_msg),
                true,
            ),
            NativeTurnReconcileOutcome::Cancelled(cancel_msg) => (
                DelegationPhase::Cancelled,
                WatchTerminalOutcome::Cancelled,
                ThreadRunState::Idle,
                Some(cancel_msg),
                true,
            ),
            NativeTurnReconcileOutcome::AcceptedIncomplete => (
                DelegationPhase::Failed,
                WatchTerminalOutcome::Interrupted,
                ThreadRunState::Idle,
                Some(
                    "原生记录确认已受理该回合，但未观察到完整成功终态（未自动重发）".to_string(),
                ),
                true,
            ),
        };
        let _ = self.db.update_thread_state_and_metrics(
            &meta.id,
            &final_state,
            &meta.turn_metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: meta.id.clone(),
            state: final_state,
            turn_metrics: meta.turn_metrics.clone(),
        });
        let notice_text = match reason_opt.as_deref() {
            Some(reason) => format!(
                "启动只读核对已确认原生记录受理回执（receipt={}），已跳过重复发送；回合终态非成功：{reason}",
                rec.receipt_id
            ),
            None => format!(
                "启动只读核对已确认原生记录受理并完成回执（receipt={}），已跳过重复发送。",
                rec.receipt_id
            ),
        };
        self.persist_and_emit_notice(
            &meta.id,
            "startup-unknown-accepted",
            notice_text.clone(),
            now,
        );
        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id: meta.id.clone(),
            accepted_by_native: true,
            message: notice_text,
        });
        if is_non_success {
            self.mark_scheduled_run_unknown_acceptance(&meta.id);
        }
        self.reconcile_delegation_terminal_from_native_evidence(
            &meta.id,
            evidence,
            del_phase,
            reason_opt.as_deref(),
            now,
        );
        self.on_target_thread_terminal(&meta.id, watch_outcome, reason_opt.as_deref(), now);
        true
    }

    /// Confirms an in-flight `dispatched` receipt via two-phase conditional confirmation (`R3-P1-01`).
    pub(super) fn confirm_in_flight_receipt_on_accept(
        &mut self,
        thread_id: &str,
        workspace_id: &str,
        live_connection_generation: Option<i64>,
        native_session_id: Option<&str>,
        native_message_id: Option<&str>,
        now: i64,
    ) {
        let Some(rec) = self.context_runtime.in_flight_receipts.remove(thread_id) else {
            return;
        };
        if let Some(sid) = native_session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = self
                .db
                .bind_fact_receipt_native_session_id(&rec.receipt_id, sid, now);
            let _ = self
                .db
                .bind_thread_frozen_prefix(thread_id, None, Some(sid), None, now);
        }
        let worktree_delta = self.effective_worktree_forbid_dirs(thread_id, workspace_id);
        let Ok(current_effective_set) = self
            .db
            .compute_effective_context_set_for_thread(thread_id, worktree_delta)
        else {
            return;
        };
        if let Ok(outcome) = self.db.confirm_fact_delivery_receipt_two_phase(
            &ConfirmFactReceiptParams {
                receipt_id: rec.receipt_id.clone(),
                thread_id: thread_id.to_string(),
                expected_attempt_id: rec.attempt_id.clone(),
                live_connection_generation,
                current_effective_set,
                native_message_id: native_message_id.map(str::to_string),
                agy_bootstrap_included: rec.agy_bootstrap_included,
            },
            now,
        ) && matches!(
            outcome,
            ReceiptConfirmOutcome::Accepted | ReceiptConfirmOutcome::AcceptedStale
        ) {
            self.context_runtime.pending_handoff_carriers.remove(thread_id);
            if let Some(edge_id) = rec.handoff_edge_id.as_deref() {
                let _ = self.db.clear_thread_handoff_pending_carrier(edge_id);
            }
            if rec.clears_relay_excerpt {
                let _ = self.db.clear_pending_relay_excerpt(thread_id, now);
            }
            if let Ok(snap) = self.build_thread_context_inspector_snapshot(thread_id, now) {
                self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
            }
        }
    }

    /// Unified Core handler for model-submitted context proposals across both `p4d-cli context
    /// propose` (Pi / Agy) and Codex `context_propose` dynamic tool (`WO-164` §6.2).
    pub(super) fn handle_context_propose(
        &mut self,
        caller: &VerifiedToolCaller,
        arguments: &serde_json::Value,
        now: i64,
    ) -> SessionToolReply {
        let approx_bytes = serde_json::to_vec(arguments).map_or(usize::MAX, |b| b.len());
        if approx_bytes > MAX_PROPOSAL_REQUEST_BYTES {
            return SessionToolReply::err(
                413,
                serde_json::json!({
                    "ok": false,
                    "status_code": 413,
                    "error": "proposal_too_large",
                    "message": format!(
                        "提议请求体超出 {} B 上限（当前 {} B）",
                        MAX_PROPOSAL_REQUEST_BYTES, approx_bytes
                    ),
                    "caller_thread_id": caller.thread_id,
                }),
            );
        }

        let Some(obj) = arguments.as_object() else {
            return SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_proposal",
                    "message": "提议参数必须为 JSON 对象",
                    "caller_thread_id": caller.thread_id,
                }),
            );
        };

        let request_id = obj
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(request_id) = request_id else {
            return SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_proposal",
                    "message": "缺少非空字符串字段 'request_id'",
                    "caller_thread_id": caller.thread_id,
                }),
            );
        };

        let kind_raw = obj
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or_default();

        let source_item_id = obj
            .get("source_item_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let source_item_seq = obj
            .get("source_item_seq")
            .and_then(serde_json::Value::as_i64);

        let payload = match kind_raw {
            "fact" => {
                let Some(topic_key) = obj
                    .get("topic_key")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_proposal",
                            "message": "fact 提议缺少字符串字段 'topic_key'",
                            "caller_thread_id": caller.thread_id,
                        }),
                    );
                };
                let Some(content) = obj
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_proposal",
                            "message": "fact 提议缺少字符串字段 'content'",
                            "caller_thread_id": caller.thread_id,
                        }),
                    );
                };
                let suggested_scope = match obj
                    .get("scope")
                    .or_else(|| obj.get("suggested_scope"))
                    .and_then(serde_json::Value::as_str)
                {
                    None => FactScopeKind::Thread,
                    Some(raw) => match FactScopeKind::from_code(raw) {
                        Some(s) => s,
                        None => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_proposal",
                                    "message": format!("不支持的 scope '{raw}'（仅允许 thread 或 project）"),
                                    "caller_thread_id": caller.thread_id,
                                }),
                            );
                        }
                    },
                };
                let fact_kind = match obj
                    .get("fact_kind")
                    .and_then(serde_json::Value::as_str)
                {
                    None => FactKind::TaskConstraint,
                    Some(raw) => match FactKind::from_code(raw) {
                        Some(k) => k,
                        None => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_proposal",
                                    "message": format!(
                                        "不支持的 fact_kind '{raw}'（允许 user_verbatim / task_constraint / acceptance_criteria / progress_checkpoint）"
                                    ),
                                    "caller_thread_id": caller.thread_id,
                                }),
                            );
                        }
                    },
                };
                ContextProposalPayload::Fact {
                    topic_key,
                    fact_kind,
                    content,
                    suggested_scope,
                }
            }
            "credential_guide" => {
                if let Some(raw_scope) = obj
                    .get("scope")
                    .or_else(|| obj.get("suggested_scope"))
                    .and_then(serde_json::Value::as_str)
                    && !raw_scope.trim().eq_ignore_ascii_case("project")
                {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_proposal",
                            "message": "credential_guide 提议作用域固定为 project，禁止指定为 thread",
                            "caller_thread_id": caller.thread_id,
                        }),
                    );
                }
                let Some(alias) = obj
                    .get("alias")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_proposal",
                            "message": "credential_guide 提议缺少字符串字段 'alias'",
                            "caller_thread_id": caller.thread_id,
                        }),
                    );
                };
                let Some(purpose) = obj
                    .get("purpose")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_proposal",
                            "message": "credential_guide 提议缺少字符串字段 'purpose'",
                            "caller_thread_id": caller.thread_id,
                        }),
                    );
                };
                let allowed_actions = match obj.get("allowed_actions") {
                    None | Some(serde_json::Value::Null) => Vec::new(),
                    Some(serde_json::Value::Array(arr)) => {
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let Some(s) = item.as_str() else {
                                return SessionToolReply::err(
                                    400,
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": 400,
                                        "error": "invalid_proposal",
                                        "message": "allowed_actions 数组元素必须均为字符串",
                                        "caller_thread_id": caller.thread_id,
                                    }),
                                );
                            };
                            out.push(s.to_string());
                        }
                        out
                    }
                    Some(_) => {
                        return SessionToolReply::err(
                            400,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_proposal",
                                "message": "allowed_actions 必须为字符串数组",
                                "caller_thread_id": caller.thread_id,
                            }),
                        );
                    }
                };
                let usage_hint = obj
                    .get("usage_hint")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                ContextProposalPayload::CredentialGuide {
                    alias,
                    purpose,
                    allowed_actions,
                    usage_hint,
                    // Model proposals always default to require_approval = true (`WO-164` §6.1).
                    require_approval: true,
                }
            }
            other => {
                return SessionToolReply::err(
                    400,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_proposal",
                        "message": format!(
                            "不支持的 kind '{other}'（仅允许 'fact' 或 'credential_guide'）"
                        ),
                        "caller_thread_id": caller.thread_id,
                    }),
                );
            }
        };

        // Fast fail-closed opt-in check matching `CoreWorker::is_long_session_enabled_for_thread`.
        if !self.is_long_session_enabled_for_thread(&caller.thread_id) {
            return SessionToolReply::err(
                403,
                serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "context_optimization_disabled",
                    "message": "当前会话未开启「超长会话优化」，已拒绝提交保留建议",
                    "caller_thread_id": caller.thread_id,
                }),
            );
        }

        match self.db.propose_context(
            ProposeContextParams {
                thread_id: caller.thread_id.clone(),
                project_id: caller.workspace_id.clone(),
                request_id,
                payload,
                source_item_id,
                source_item_seq,
            },
            now,
        ) {
            Ok(ProposeContextOutcome::Pending {
                proposal,
                superseded_count,
                affected_thread_ids,
            }) => {
                for tid in &affected_thread_ids {
                    if let Ok(snap) = self.build_thread_context_inspector_snapshot(tid, now) {
                        self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                    }
                }
                SessionToolReply::ok(serde_json::json!({
                    "ok": true,
                    "status": "pending",
                    "proposal_id": proposal.proposal_id,
                    "proposal_seq": proposal.proposal_seq,
                    "superseded_count": superseded_count,
                    "requires_human_approval": true,
                }))
            }
            Ok(ProposeContextOutcome::Duplicate {
                proposal_id,
                proposal_seq,
                status,
            }) => SessionToolReply::ok(serde_json::json!({
                "ok": true,
                "status": "duplicate",
                "proposal_id": proposal_id,
                "proposal_seq": proposal_seq,
                "proposal_status": status.code(),
                "requires_human_approval": status == crate::context::ContextProposalStatus::Pending,
            })),
            Ok(ProposeContextOutcome::AlreadyActive {
                superseded_count,
                affected_thread_ids,
            }) => {
                for tid in &affected_thread_ids {
                    if let Ok(snap) = self.build_thread_context_inspector_snapshot(tid, now) {
                        self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                    }
                }
                SessionToolReply::ok(serde_json::json!({
                    "ok": true,
                    "status": "already_active",
                    "superseded_count": superseded_count,
                    "requires_human_approval": false,
                }))
            }
            Ok(ProposeContextOutcome::Suppressed { reason }) => SessionToolReply::ok(
                serde_json::json!({
                    "ok": true,
                    "status": "suppressed",
                    "reason": reason,
                    "requires_human_approval": false,
                }),
            ),
            Err(err) => SessionToolReply::err(
                err.status_code(),
                serde_json::json!({
                    "ok": false,
                    "status_code": err.status_code(),
                    "error": err.error_code(),
                    "message": err.to_string(),
                    "caller_thread_id": caller.thread_id,
                }),
            ),
        }
    }

    /// Computes the live [`crate::context::ExpectedContextTarget`] from archived host facts/guides
    /// for a remote Peer RPC `resolve_context_proposal` decision (`WO-207`).
    pub(super) fn compute_expected_context_target_for_decision(
        &self,
        thread_id: &str,
        project_id: &str,
        decision: &crate::context::ContextProposalDecision,
    ) -> Result<crate::context::ExpectedContextTarget, StoreError> {
        match decision {
            crate::context::ContextProposalDecision::Ignore => {
                Ok(crate::context::ExpectedContextTarget::Missing)
            }
            crate::context::ContextProposalDecision::KeepFact {
                scope, topic_key, ..
            } => {
                let Ok(norm_key) = crate::context::normalize_topic_key(topic_key) else {
                    return Ok(crate::context::ExpectedContextTarget::Missing);
                };
                let active_facts = match scope {
                    FactScopeKind::Thread => {
                        self.db.list_pinned_facts_for_thread(thread_id, true)?
                    }
                    FactScopeKind::Project => {
                        self.db.list_pinned_facts_for_project(project_id, true)?
                    }
                };
                if let Some(existing) = active_facts
                    .into_iter()
                    .find(|f| f.topic_key.as_deref() == Some(norm_key.as_str()))
                {
                    Ok(crate::context::ExpectedContextTarget::Existing {
                        record_id: existing.fact_id,
                        revision: existing.revision,
                    })
                } else {
                    Ok(crate::context::ExpectedContextTarget::Missing)
                }
            }
            crate::context::ContextProposalDecision::RegisterCredentialGuide { alias, .. } => {
                let trimmed = alias.trim();
                let guides = self.db.list_project_credential_guides(project_id, false)?;
                if let Some(existing) = guides.into_iter().find(|g| g.alias == trimmed) {
                    Ok(crate::context::ExpectedContextTarget::Existing {
                        record_id: existing.guide_id,
                        revision: existing.revision,
                    })
                } else {
                    Ok(crate::context::ExpectedContextTarget::Missing)
                }
            }
        }
    }

    /// Shared execution path for desktop `UiCommand::ResolveContextProposal` and Peer RPC
    /// `resolve_context_proposal`: runs Pi sidecar Step-0 invalidation, commits SQLite
    /// `resolve_context_proposal`, refreshes live Pi sidecars, and emits
    /// `CoreEvent::ThreadContextInspectorLoaded` + project context updates (`WO-164`, `WO-207`).
    pub(super) fn execute_resolve_context_proposal(
        &mut self,
        thread_id: &str,
        proposal_id: String,
        expected_proposal_seq: i64,
        expected_target: crate::context::ExpectedContextTarget,
        decision: crate::context::ContextProposalDecision,
        now: i64,
    ) -> Result<crate::store::ContextMutationResult, crate::store::ContextMutationError> {
        let meta = self.db.get_thread_metadata(thread_id, now).ok().flatten();
        let (step0_pi_tids, step0_pid): (Vec<String>, Option<String>) = match &decision {
            crate::context::ContextProposalDecision::Ignore => (Vec::new(), None),
            crate::context::ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Thread,
                ..
            } => {
                if let Some(ref m) = meta
                    && m.harness == HarnessKind::Pi
                {
                    self.invalidate_active_pi_sidecar_step0(thread_id, &m.workspace_id, now);
                    (vec![thread_id.to_string()], Some(m.workspace_id.clone()))
                } else {
                    (Vec::new(), None)
                }
            }
            crate::context::ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Project,
                ..
            }
            | crate::context::ContextProposalDecision::RegisterCredentialGuide { .. } => {
                if let Some(ref m) = meta {
                    (
                        self.invalidate_pi_sidecars_for_project_step0(&m.workspace_id, now),
                        Some(m.workspace_id.clone()),
                    )
                } else {
                    (Vec::new(), None)
                }
            }
        };
        let mut_res = self.db.resolve_context_proposal(
            crate::store::ResolveContextProposalParams {
                thread_id: thread_id.to_string(),
                proposal_id,
                expected_proposal_seq,
                expected_target,
                decision: decision.clone(),
            },
            now,
        )?;
        if let Some(ref pid) = step0_pid {
            self.refresh_live_pi_sidecars_after_tx(&step0_pi_tids, pid, now);
        }
        for tid in &mut_res.affected_thread_ids {
            if let Ok(snap) = self.build_thread_context_inspector_snapshot(tid, now) {
                self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
            }
        }
        let is_project_mutation = matches!(
            decision,
            crate::context::ContextProposalDecision::KeepFact {
                scope: FactScopeKind::Project,
                ..
            } | crate::context::ContextProposalDecision::RegisterCredentialGuide { .. }
        );
        if is_project_mutation
            && let Ok(ev) = self.build_project_context_event(&mut_res.project_id, now)
        {
            self.emit(ev);
        }
        Ok(mut_res)
    }

    /// Marks the active in-flight receipt for `thread_id` as `failed` or `unknown` according to
    /// `kind` (`WO-160` P1-02, R2-P1-03, R3-P1-01).
    pub(super) fn settle_in_flight_receipt_with_kind(
        &mut self,
        thread_id: &str,
        kind: InFlightReceiptSettlementKind,
        now: i64,
    ) {
        match kind {
            InFlightReceiptSettlementKind::ExplicitCancel => {
                if let Some(rec) = self.context_runtime.in_flight_receipts.remove(thread_id) {
                    let _ = self
                        .db
                        .mark_fact_delivery_receipt_failed(&rec.receipt_id, now);
                    if let Some(edge_id) = rec.handoff_edge_id.as_deref() {
                        let _ = self.db.clear_thread_handoff_pending_carrier(edge_id);
                    }
                }
                if let Some(carrier) = self
                    .context_runtime
                    .pending_handoff_carriers
                    .remove(thread_id)
                {
                    let _ = self
                        .db
                        .clear_thread_handoff_pending_carrier(&carrier.edge_id);
                    if let Some(init_rid) = carrier.initial_receipt_id.as_deref() {
                        let _ = self.db.mark_fact_delivery_receipt_failed(init_rid, now);
                    }
                }
                if let Ok(Some(persisted)) = self.db.get_pending_staged_handoff_carrier(thread_id) {
                    let _ = self
                        .db
                        .mark_fact_delivery_receipt_failed(&persisted.staged_receipt_id, now);
                    let _ = self
                        .db
                        .clear_thread_handoff_pending_carrier(&persisted.edge_id);
                }
            }
            InFlightReceiptSettlementKind::UnknownAcceptance => {
                let Some(rec) = self.context_runtime.in_flight_receipts.remove(thread_id) else {
                    return;
                };
                let _ = self
                    .db
                    .mark_fact_delivery_receipt_unknown(&rec.receipt_id, now);
                self.context_runtime
                    .pending_handoff_carriers
                    .remove(thread_id);
            }
            InFlightReceiptSettlementKind::ExplicitRejection => {
                let Some(rec) = self.context_runtime.in_flight_receipts.remove(thread_id) else {
                    return;
                };
                if let Some(edge_id) = rec.handoff_edge_id.as_deref() {
                    match self.db.fail_receipt_and_restage_handoff_carrier(
                        &rec.receipt_id,
                        thread_id,
                        edge_id,
                        now,
                    ) {
                        Ok(Some((new_rid, new_digest))) => {
                            if let Some(carrier) = self
                                .context_runtime
                                .pending_handoff_carriers
                                .get_mut(thread_id)
                            {
                                carrier.initial_receipt_id = Some(new_rid);
                                carrier.initial_effective_digest = Some(new_digest);
                            }
                        }
                        _ => {
                            let _ = self
                                .db
                                .mark_fact_delivery_receipt_failed(&rec.receipt_id, now);
                            if let Some(carrier) = self
                                .context_runtime
                                .pending_handoff_carriers
                                .get_mut(thread_id)
                            {
                                carrier.initial_receipt_id = None;
                            }
                        }
                    }
                } else {
                    let _ = self
                        .db
                        .mark_fact_delivery_receipt_failed(&rec.receipt_id, now);
                    if let Some(carrier) = self
                        .context_runtime
                        .pending_handoff_carriers
                        .get_mut(thread_id)
                    {
                        carrier.initial_receipt_id = None;
                    }
                }
            }
        }
    }

    /// Marks the active in-flight receipt for `thread_id` as `failed` (explicit rejection) or
    /// `unknown` (transport unknown acceptance).
    pub(super) fn settle_in_flight_receipt_on_error(
        &mut self,
        thread_id: &str,
        is_unknown_acceptance: bool,
        now: i64,
    ) {
        let kind = if is_unknown_acceptance {
            InFlightReceiptSettlementKind::UnknownAcceptance
        } else {
            InFlightReceiptSettlementKind::ExplicitRejection
        };
        self.settle_in_flight_receipt_with_kind(thread_id, kind, now);
    }

    /// Settles a `staged` receipt that failed locally BEFORE `mark_receipt_dispatched_before_wire`
    /// promoted it into `in_flight_receipts` (`P2-R4-01`).
    pub(super) fn settle_staged_receipt_before_dispatch(
        &mut self,
        thread_id: &str,
        staged_receipt: Option<&InFlightFactReceipt>,
        now: i64,
    ) {
        let Some(rec) = staged_receipt else {
            return;
        };
        if let Some(edge_id) = rec.handoff_edge_id.as_deref() {
            match self.db.fail_receipt_and_restage_handoff_carrier(
                &rec.receipt_id,
                thread_id,
                edge_id,
                now,
            ) {
                Ok(Some((new_rid, new_digest))) => {
                    if let Some(carrier) = self
                        .context_runtime
                        .pending_handoff_carriers
                        .get_mut(thread_id)
                    {
                        carrier.initial_receipt_id = Some(new_rid);
                        carrier.initial_effective_digest = Some(new_digest);
                    }
                }
                _ => {
                    let _ = self
                        .db
                        .mark_fact_delivery_receipt_failed(&rec.receipt_id, now);
                    if let Some(carrier) = self
                        .context_runtime
                        .pending_handoff_carriers
                        .get_mut(thread_id)
                    {
                        carrier.initial_receipt_id = None;
                    }
                }
            }
        } else {
            let _ = self
                .db
                .mark_fact_delivery_receipt_failed(&rec.receipt_id, now);
        }
    }

    /// Category 1 failure handler (`R3-P1-03`, `R4-P1-02`): strictly for confirmed pre-wire
    /// failures (`dispatch_attempted == false`, e.g. 4096 B fact budget overflow, Band 0 window
    /// overflow, secret scan block, ReadOnlyReview isolation preflight block).
    ///
    /// - Reverts parent watch wake via `revert_in_flight_watch_wake_to_pending()` (keeping in-memory
    ///   cleanup and circuit-breaker semantics intact).
    /// - Suppresses Schedule model fallback when `is_config_error == true` (while preserving
    ///   WO-223 `StartupTimeout` fallback for legitimate pre-dispatch startup timeouts!).
    /// - Settles child delegation (`Failed`) and wakes any target Watches (`on_target_thread_terminal`).
    pub(super) fn finalize_local_preflight_failure(
        &mut self,
        thread: &ThreadSummary,
        staged_receipt: Option<&InFlightFactReceipt>,
        operation: &str,
        reason: &str,
        is_config_error: bool,
        now: i64,
    ) {
        self.settle_staged_receipt_before_dispatch(&thread.id, staged_receipt, now);
        // WO-160 (P1-10): Any local preflight failure on a review thread MUST irreversibly settle
        // its pending verification as `unchecked` so it can never linger in `pending`.
        let _ = self
            .db
            .finalize_pending_verification_unchecked_for_review_thread(
                &thread.id,
                &format!("验收回合本地前置校验失败（{reason}），终裁 unchecked"),
                now,
            );
        self.settle_in_flight_receipt_on_error(&thread.id, false, now);
        self.clear_child_turn_activity(&thread.id);
        self.on_long_session_compaction_finished(&thread.id, false, now);

        let idle = ThreadRunState::Idle;
        let _ = self
            .db
            .update_thread_state_and_metrics(&thread.id, &idle, &thread.turn_metrics, now);
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: thread.id.clone(),
            state: idle,
            turn_metrics: thread.turn_metrics.clone(),
        });

        let watch_failure_action =
            self.revert_in_flight_watch_wake_to_pending(&thread.id, reason, now);
        if is_config_error {
            self.suppress_scheduled_run_fallback_for_config_error(&thread.id);
        }
        self.record_delegation_terminal_for_child(
            &thread.id,
            DelegationPhase::Failed,
            Some(reason),
            now,
        );
        self.on_target_thread_terminal(
            &thread.id,
            WatchTerminalOutcome::Failed,
            Some(reason),
            now,
        );

        if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
            self.persist_and_emit_notice(
                &thread.id,
                "context-preflight-err",
                format!("发送前置校验拦截：{reason}"),
                now,
            );
        }
        self.emit(CoreEvent::Error {
            operation: operation.into(),
            message: reason.to_string(),
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NativeTurnReconcileOutcome {
    Succeeded,
    Failed(String),
    Cancelled(String),
    AcceptedIncomplete,
}

fn extract_structured_text_content(content: Option<&serde_json::Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        if matches!(
            block.get("type").and_then(serde_json::Value::as_str),
            Some("text" | "input_text" | "output_text")
        ) && let Some(text) = block.get("text").and_then(serde_json::Value::as_str)
            && !text.is_empty()
        {
            parts.push(text);
        }
    }
    parts.join("\n")
}

/// Structurally parses a Pi JSONL session file to determine whether `receipt_id` was accepted as
/// a user prompt AND strictly verifies its within-turn terminal outcome (`WO-160` R2-P1-05).
///
/// - Stops strictly at the next `role == "user"` entry (turn boundary).
/// - Never treats `stopReason == "error"` / `"aborted"` / `"toolUse"`, `toolCall` blocks,
///   non-empty `errorMessage`, or missing `stopReason` as `Succeeded`.
fn parse_pi_jsonl_turn_outcome(raw: &str, receipt_id: &str) -> Option<NativeTurnReconcileOutcome> {
    let needle_quoted = format!("receipt={receipt_id}");
    let mut in_target_turn = false;
    let mut outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let msg = if val.get("type").and_then(serde_json::Value::as_str) == Some("message") {
            let Some(inner) = val.get("message").filter(|v| v.is_object()) else {
                continue;
            };
            inner
        } else if val.get("role").and_then(serde_json::Value::as_str).is_some() {
            &val
        } else {
            continue;
        };
        let role = msg
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();

        if !in_target_turn {
            if role == "user" {
                let text = extract_structured_text_content(msg.get("content"));
                if text.contains(&needle_quoted) || text.contains(receipt_id) {
                    in_target_turn = true;
                    outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
                }
            }
            continue;
        }

        match role {
            "user" => break,
            "toolResult" | "tool" => {
                outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
            }
            "assistant" => {
                let stop_reason = msg
                    .get("stopReason")
                    .or_else(|| msg.get("stop_reason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim);
                let error_message = msg
                    .get("errorMessage")
                    .or_else(|| msg.get("error_message"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let has_tool_call = msg
                    .get("content")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|b| {
                            matches!(
                                b.get("type").and_then(serde_json::Value::as_str),
                                Some("toolCall" | "tool_call" | "toolUse" | "tool_use")
                            )
                        })
                    });

                if error_message.is_some()
                    || stop_reason.is_some_and(|s| {
                        s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("failed")
                    })
                {
                    outcome = NativeTurnReconcileOutcome::Failed(
                        error_message
                            .map(clean_diagnostic)
                            .unwrap_or_else(|| "Pi 原生记录显示该回合以 error 结束".to_string()),
                    );
                } else if stop_reason.is_some_and(|s| {
                    s.eq_ignore_ascii_case("aborted")
                        || s.eq_ignore_ascii_case("cancelled")
                        || s.eq_ignore_ascii_case("canceled")
                }) {
                    outcome = NativeTurnReconcileOutcome::Cancelled(
                        "Pi 原生记录显示该回合已中止".to_string(),
                    );
                } else if has_tool_call
                    || stop_reason.is_some_and(|s| {
                        s.eq_ignore_ascii_case("toolUse")
                            || s.eq_ignore_ascii_case("tool_use")
                            || s.eq_ignore_ascii_case("tool_calls")
                    })
                {
                    outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
                } else if stop_reason.is_some_and(|s| {
                    s.eq_ignore_ascii_case("stop")
                        || s.eq_ignore_ascii_case("end_turn")
                        || s.eq_ignore_ascii_case("length")
                }) {
                    outcome = NativeTurnReconcileOutcome::Succeeded;
                } else {
                    outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
                }
            }
            _ => {}
        }
    }

    in_target_turn.then_some(outcome)
}

/// Structurally parses an Agy `transcript[_full].jsonl` file to determine whether `receipt_id`
/// was accepted as a `USER_INPUT` AND strictly verifies its within-turn terminal outcome
/// (`WO-160` R2-P1-05, R3-P1-02).
///
/// - Stops strictly at the next `USER_INPUT` OR autonomous-wake / server-restart `SYSTEM_MESSAGE`
///   boundary (matching `agy_background::is_system_message_turn_boundary`).
/// - Never allows a later `PLANNER_RESPONSE` to overwrite an already-reached terminal `Failed` or
///   `Cancelled` outcome back into `Succeeded`.
/// - Treats `ERROR_MESSAGE`, error/cancelled `PLANNER_RESPONSE`, thinking-only `PLANNER_RESPONSE`
///   (empty visible `content`), tool-calling `PLANNER_RESPONSE` (including `truncated_fields`
///   containing `tool_calls`), or trailing tool steps as non-success (`Failed` / `Cancelled` /
///   `AcceptedIncomplete`), NEVER `Succeeded`.
fn parse_agy_jsonl_turn_outcome(
    raw: &str,
    receipt_id: &str,
    native_session_id: Option<&str>,
    native_status: AgyNativeStatus,
) -> Option<NativeTurnReconcileOutcome> {
    let needle_quoted = format!("receipt={receipt_id}");
    let mut in_target_turn = false;
    let mut saw_later_boundary = false;
    let mut outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let entry_type = val
            .get("type")
            .and_then(serde_json::Value::as_str)
            .map(str::trim);
        let role = val
            .get("role")
            .and_then(serde_json::Value::as_str)
            .map(str::trim);
        let is_user_entry = matches!(entry_type, Some("USER_INPUT"))
            || (entry_type.is_none() && role == Some("user"));

        if !in_target_turn {
            if is_user_entry {
                let text = extract_structured_text_content(val.get("content"));
                if text.contains(&needle_quoted) || text.contains(receipt_id) {
                    in_target_turn = true;
                    outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
                }
            }
            continue;
        }

        if is_user_entry {
            saw_later_boundary = true;
            break;
        }

        match entry_type {
            Some("SYSTEM_MESSAGE") => {
                // WO-160 (R3-P1-02): An autonomous wake or server-restart `SYSTEM_MESSAGE` ends
                // the primary user turn boundary so subsequent autonomous wake `PLANNER_RESPONSE`
                // entries can NEVER overwrite a failed/cancelled/incomplete primary turn.
                if crate::harness::agy_background::is_system_message_turn_boundary(
                    &val,
                    native_session_id,
                ) {
                    saw_later_boundary = true;
                    break;
                }
            }
            Some("ERROR_MESSAGE") => {
                let err_raw = val
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| extract_structured_text_content(val.get("content")));
                let err_msg = if err_raw.trim().is_empty() {
                    "Agy 原生记录显示该回合以 ERROR_MESSAGE 结束".to_string()
                } else {
                    clean_diagnostic(&err_raw)
                };
                outcome = NativeTurnReconcileOutcome::Failed(err_msg);
            }
            Some("PLANNER_RESPONSE") => {
                // Once the turn has already recorded an explicit terminal failure or cancellation,
                // never allow any trailing response to overwrite it back to `Succeeded`.
                if matches!(
                    outcome,
                    NativeTurnReconcileOutcome::Failed(_)
                        | NativeTurnReconcileOutcome::Cancelled(_)
                ) {
                    continue;
                }
                let status = val
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim);
                let stop_reason = val
                    .get("stop_reason")
                    .or_else(|| val.get("stopReason"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim);
                let err_field = val
                    .get("error")
                    .or_else(|| val.get("error_message"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let has_truncated_tool_calls = val
                    .get("truncated_fields")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|v| {
                            matches!(
                                v.as_str(),
                                Some("tool_calls" | "toolCalls" | "function_calls")
                            )
                        })
                    });
                let has_tool_calls = has_truncated_tool_calls
                    || val
                        .get("tool_calls")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    || val
                        .get("toolCalls")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    || val
                        .get("function_calls")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    || val
                        .get("has_tool_calls")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true);
                let visible_content = extract_structured_text_content(val.get("content"));

                if err_field.is_some()
                    || status.is_some_and(|s| {
                        s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("failed")
                    })
                    || stop_reason.is_some_and(|s| {
                        s.eq_ignore_ascii_case("error") || s.eq_ignore_ascii_case("failed")
                    })
                {
                    outcome = NativeTurnReconcileOutcome::Failed(
                        err_field
                            .map(clean_diagnostic)
                            .unwrap_or_else(|| "Agy 原生记录显示该回合执行失败".to_string()),
                    );
                } else if status.is_some_and(|s| {
                    s.eq_ignore_ascii_case("cancelled")
                        || s.eq_ignore_ascii_case("canceled")
                        || s.eq_ignore_ascii_case("aborted")
                }) || stop_reason.is_some_and(|s| {
                    s.eq_ignore_ascii_case("cancelled")
                        || s.eq_ignore_ascii_case("canceled")
                        || s.eq_ignore_ascii_case("aborted")
                }) {
                    outcome = NativeTurnReconcileOutcome::Cancelled(
                        "Agy 原生记录显示该回合已取消".to_string(),
                    );
                } else if has_tool_calls
                    || stop_reason.is_some_and(|s| {
                        !(s.eq_ignore_ascii_case("end_turn")
                            || s.eq_ignore_ascii_case("stop")
                            || s.eq_ignore_ascii_case("completed")
                            || s.eq_ignore_ascii_case("length"))
                    })
                    || status.is_some_and(|s| {
                        !(s.eq_ignore_ascii_case("done")
                            || s.eq_ignore_ascii_case("completed")
                            || s.eq_ignore_ascii_case("end_turn")
                            || s.eq_ignore_ascii_case("stop"))
                    })
                    || visible_content.trim().is_empty()
                {
                    outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
                } else {
                    outcome = NativeTurnReconcileOutcome::Succeeded;
                }
            }
            Some(other) => {
                // Any subsequent non-metadata step (tool call / command / file step) after an
                // earlier planner response proves the turn had not yet reached a final answer.
                let is_benign_meta = other.eq_ignore_ascii_case("CHECKPOINT")
                    || other.eq_ignore_ascii_case("USAGE")
                    || other.eq_ignore_ascii_case("METRICS");
                if !is_benign_meta && outcome == NativeTurnReconcileOutcome::Succeeded {
                    outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
                }
            }
            None => {}
        }
    }

    if in_target_turn
        && !saw_later_boundary
        && native_status == AgyNativeStatus::Running
        && outcome == NativeTurnReconcileOutcome::Succeeded
    {
        outcome = NativeTurnReconcileOutcome::AcceptedIncomplete;
    }

    in_target_turn.then_some(outcome)
}

fn strip_deleted_project_lines_from_relay_excerpt(excerpt: &str) -> String {
    excerpt
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.starts_with("- 工作区：")
                && !trimmed.starts_with("项目目录:")
                && !trimmed.contains("原项目约定")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
