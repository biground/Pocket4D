//! Unified per-engine context injection, write-before-wire receipt staging, two-phase
//! confirmation, Pi sidecar Step-0 invalidation/reconciliation, and three-category dispatch
//! failure routing (`WO-160` Phase 2).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::context::{
    AGY_FIRST_TURN_BOOTSTRAP_NO_SKILL, AGY_FIRST_TURN_BOOTSTRAP_WITH_SKILL,
    CONTEXT_TEMPLATE_VERSION, EnvelopeMeta, FactBlockRenderOutcome, FrozenPrefixInput,
    FrozenPrefixRecord, MAX_PINNED_FACTS_BYTES, PI_SIDECAR_SCHEMA_VERSION, PiContextSidecarPayload,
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
    DelegationVerificationRecord, ReceiptConfirmOutcome, StageFactReceiptParams,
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

/// Active fact delivery receipt tracked between final send-point staging and engine confirmation.
#[derive(Debug, Clone)]
pub(super) struct InFlightFactReceipt {
    pub receipt_id: String,
    pub attempt_id: String,
    pub connection_generation: Option<i64>,
    pub agy_bootstrap_included: bool,
    pub handoff_edge_id: Option<String>,
    pub clears_relay_excerpt: bool,
}

/// Prepared wire payload produced strictly at the final engine send point (NEVER in `dispatch.rs`).
#[derive(Debug, Clone)]
pub(super) struct PreparedWirePayload {
    pub wire_content: String,
    pub staged_receipt: Option<InFlightFactReceipt>,
    pub recovered_images: Option<Vec<ImageAttachment>>,
}

/// Consolidated WO-160 context runtime & dual-client ReadOnlyReview state embedded in [`CoreWorker`].
#[derive(Default)]
pub(super) struct ContextRuntimeState {
    pub enable_managed_skill_sync: bool,
    pub enable_managed_pi_extension: bool,
    pub managed_skill_root: Option<PathBuf>,
    pub managed_skill_active: bool,
    pub in_flight_receipts: HashMap<String, InFlightFactReceipt>,
    pub pending_handoff_carriers: HashMap<String, PendingHandoffCarrier>,
    pub pending_agy_manual_compact_windows: HashMap<String, (Option<i64>, i64)>,
    pub pending_codex_compact_threads: HashSet<String>,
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

    /// Determines the authoritative [`CodexClientRole`] for `local_tid` strictly from persisted
    /// SQLite `threads.capability_profile` (`R3-P0-01`). NEVER falls back from `ReadOnlyReview`
    /// to `Standard`.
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
                        "必留事实与动态策略渲染总字节（{actual_bytes} B）超出 {max_bytes} B 上限（超出 {over_by_bytes} B），已拒绝静默裁剪，请先精简或撤销部分必留事实"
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
                .map(|persisted| PendingHandoffCarrier {
                    edge_id: persisted.edge_id,
                    non_fact_body: persisted.non_fact_body,
                    target_window_tokens: persisted.target_window_tokens,
                    replay_user_input: persisted.replay_user_input,
                    initial_receipt_id: Some(persisted.staged_receipt_id),
                    initial_effective_digest: Some(persisted.initial_effective_digest),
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
            if effective_user_body.trim().is_empty() {
                effective_user_body =
                    crate::delegation::tools::format_prompt_with_references_and_annotations(
                        &replay.user_content,
                        &replay.references,
                        &replay.annotations,
                    );
                if !replay.images.is_empty() {
                    recovered_images = Some(replay.images.clone());
                }
            }
        }

        // Compute dynamic worktree forbid delta for Agy (no static prefix) or changed policy.
        let worktree_delta = if thread.harness == HarnessKind::Agy {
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
                    "必留事实与动态策略渲染总字节（{actual_bytes} B）超出 {max_bytes} B 上限（超出 {over_by_bytes} B），已拒绝静默裁剪，请先精简或撤销部分必留事实"
                ));
            }
        };

        // Determine if Agy requires its one-shot concise first-turn bootstrap (`<= 260 B`).
        // Never inject an optional text bootstrap into a pure image-only turn (no text body and
        // no pending handoff/relay/facts) so image-only ACP payloads omit empty text blocks.
        let needs_agy_bootstrap = thread.harness == HarnessKind::Agy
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
                .map_err(|err| format!("暂存必留事实投递回执失败：{err}"))?,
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
        };

        Ok(PreparedWirePayload {
            wire_content,
            staged_receipt: Some(inflight),
            recovered_images,
        })
    }

    /// Write-before-wire persistence barrier (`R3-P1-03`): promotes `staged -> dispatched` right
    /// BEFORE writing the request frame onto the external engine transport, and registers it in
    /// `context_runtime.in_flight_receipts`.
    pub(super) fn mark_receipt_dispatched_before_wire(
        &mut self,
        thread_id: &str,
        receipt: Option<InFlightFactReceipt>,
        native_session_id: Option<&str>,
        connection_generation: Option<i64>,
        request_ref: Option<&str>,
        now: i64,
    ) {
        let Some(mut rec) = receipt else {
            return;
        };
        if connection_generation.is_some() {
            rec.connection_generation = connection_generation;
        }
        let _ = self.db.mark_fact_delivery_receipt_dispatched(
            &rec.receipt_id,
            native_session_id,
            rec.connection_generation,
            request_ref,
            now,
        );
        self.context_runtime
            .in_flight_receipts
            .insert(thread_id.to_string(), rec);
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
            if let Some(ref edge_id) = rec.handoff_edge_id {
                let _ = self.db.clear_thread_handoff_pending_carrier(edge_id);
            }
            if rec.clears_relay_excerpt {
                let _ = self.db.clear_pending_relay_excerpt(thread_id, now);
            }
        }
    }

    /// Marks the active in-flight receipt for `thread_id` as `failed` or `unknown`.
    pub(super) fn settle_in_flight_receipt_on_error(
        &mut self,
        thread_id: &str,
        is_unknown_acceptance: bool,
        now: i64,
    ) {
        let Some(rec) = self.context_runtime.in_flight_receipts.remove(thread_id) else {
            return;
        };
        if is_unknown_acceptance {
            let _ = self
                .db
                .mark_fact_delivery_receipt_unknown(&rec.receipt_id, now);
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
        if let Some(rec) = staged_receipt {
            let _ = self
                .db
                .mark_fact_delivery_receipt_failed(&rec.receipt_id, now);
        }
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
