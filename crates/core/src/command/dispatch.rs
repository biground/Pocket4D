//! UI command dispatch, prompt enqueueing, interaction resolution, and notice persistence.

use super::*;
use crate::harness::agy::AgyModeEntry;

/// Synthetic key caching the latest probed agy catalog (`configOptions`, `availableModels`,
/// `supports_image_prompt`) for new-session drafts before any live agy thread exists.
const AGY_CATALOG_PROBE_KEY: &str = "__agy-catalog-probe__";

/// Sends a background worker result without ever deadlocking on shutdown when the bounded
/// `async_result_tx` channel is full (`WO-006`).
fn send_async_result_cancellable(
    tx: &Sender<WorkerAsyncResult>,
    cancel: &AtomicBool,
    mut msg: WorkerAsyncResult,
) -> bool {
    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        match tx.send_timeout(msg, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(flume::SendTimeoutError::Timeout(returned)) => {
                msg = returned;
            }
            Err(flume::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
}

impl CoreWorker {
    pub(super) fn enqueue_and_dispatch_prompt(
        &mut self,
        submitted_thread: ThreadSummary,
        harness_prompt: String,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) {
        self.enqueue_and_dispatch_prompt_with_images(
            submitted_thread,
            harness_prompt,
            Vec::new(),
            model_id,
            thinking_level,
            None,
            now,
        );
    }

    pub(super) fn has_steerable_active_turn(&self, thread_id: &str, harness: HarnessKind) -> bool {
        match harness {
            HarnessKind::Codex => {
                let role_has_factory = self
                    .try_codex_role_for_thread(thread_id)
                    .ok()
                    .is_some_and(|role| self.has_codex_factory_for_role(role));
                role_has_factory
                    && self
                        .active_turns
                        .get(thread_id)
                        .is_some_and(|active| !active.turn_id.trim().is_empty())
                    && !self.interrupting_turns.contains_key(thread_id)
                    && !self.compacting_threads.contains(thread_id)
            }
            HarnessKind::Pi => {
                self.pi_factory.is_some()
                    && self.active_pi_turns.contains_key(thread_id)
                    && self.pi_clients.contains_key(thread_id)
            }
            other if other.is_acp() => {
                self.acp_factory_for(other).is_some()
                    && self.active_agy_turns.contains_key(thread_id)
                    && (self.active_agy_turns.get(thread_id).is_some_and(|t| {
                        t.deferred_steers.is_some() || !t.unfinished_frames.is_empty()
                    }) || (self.agy_clients.contains_key(thread_id)
                        && self.agy_session_ids.contains_key(thread_id)))
            }
            _ => false,
        }
    }

    pub(super) fn has_active_or_launching_turn(
        &self,
        thread_id: &str,
        harness: HarnessKind,
    ) -> bool {
        match harness {
            HarnessKind::Codex => {
                self.active_turns.contains_key(thread_id)
                    || self.pending_turn_launches.has_pending(thread_id)
            }
            HarnessKind::Pi => self.active_pi_turns.contains_key(thread_id),
            other if other.is_acp() => self.active_agy_turns.contains_key(thread_id),
            _ => false,
        }
    }

    pub(super) fn enqueue_and_dispatch_prompt_with_images(
        &mut self,
        submitted_thread: ThreadSummary,
        harness_prompt: String,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        prediction: Option<PredictionRequest>,
        now: i64,
    ) {
        let _ = self.enqueue_and_dispatch_prompt_with_images_and_policy(
            submitted_thread,
            harness_prompt,
            images,
            model_id,
            thinking_level,
            prediction,
            PromptSteerPolicy::Auto,
            &mut None,
            now,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn enqueue_and_dispatch_prompt_with_images_and_policy(
        &mut self,
        submitted_thread: ThreadSummary,
        harness_prompt: String,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        prediction: Option<PredictionRequest>,
        steer_policy: PromptSteerPolicy,
        pending_steer_reply: &mut Option<PendingRemoteSteerReply>,
        now: i64,
    ) -> (bool, Option<String>) {
        let effective_harness = submitted_thread.harness;
        // WO-160: Context envelope assembly, pinned facts, handoff Band 0, and relay excerpts
        // are deferred strictly to each engine's final send point (never consumed prematurely here).
        let effective_model_id = model_id
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .or_else(|| submitted_thread.model_id.clone());
        let effective_thinking_level = thinking_level.or(submitted_thread.thinking_level);
        if effective_harness == HarnessKind::Codex {
            let codex_role = match self.try_codex_role_for_thread(&submitted_thread.id) {
                Ok(role) => role,
                Err(reason) => {
                    self.finalize_local_preflight_failure(
                        &submitted_thread,
                        None,
                        "CodexSubmitPrompt",
                        &reason,
                        true,
                        now,
                    );
                    return (false, Some(reason));
                }
            };
            if self.has_codex_factory_for_role(codex_role) {
                let queued_prompt = QueuedCodexPrompt {
                    thread: submitted_thread.clone(),
                    content: harness_prompt,
                    prediction,
                    images,
                    model_id: effective_model_id,
                    thinking_level: effective_thinking_level,
                    submitted_at: Instant::now(),
                };
                match self.codex_lifecycle.enqueue_prompt(queued_prompt) {
                    PromptEnqueueAction::DispatchNow(prompt) => {
                        return self.dispatch_codex_prompt_with_policy(
                            &prompt.thread,
                            &prompt.content,
                            prompt.images,
                            prompt.model_id,
                            prompt.thinking_level,
                            prompt.submitted_at,
                            prompt.prediction,
                            steer_policy,
                            pending_steer_reply,
                        );
                    }
                    PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                        let waiting_state = ThreadRunState::Running {
                            action_summary: "等待空闲进程回收完成，即将恢复会话…".to_string(),
                        };
                        let metrics = submitted_thread.turn_metrics.clone();
                        let _ = self.db.update_thread_state_and_metrics(
                            &submitted_thread.id,
                            &waiting_state,
                            &metrics,
                            now,
                        );
                        self.emit(CoreEvent::ThreadStateUpdated {
                            thread_id: submitted_thread.id,
                            state: waiting_state,
                            turn_metrics: metrics,
                        });
                        self.emit_reclaim_report(
                            ReclaimPhase::Reclaiming,
                            Vec::new(),
                            format!(
                                "回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复并发送…"
                            ),
                        );
                    }
                }
                return (false, Some("Codex 空闲进程正在回收中，暂无法插话".to_string()));
            }
            if codex_role == CodexClientRole::ReadOnlyReview {
                let reason =
                    "readonly_isolation_unverified: 独立只读验收 Codex 客户端未配置（禁止回落普通客户端）";
                self.finalize_local_preflight_failure(
                    &submitted_thread,
                    None,
                    "CodexSubmitPrompt",
                    reason,
                    true,
                    now,
                );
                return (false, Some(reason.to_string()));
            }
        } else if effective_harness == HarnessKind::Pi && self.pi_factory.is_some() {
            let queued_prompt = QueuedPiPrompt {
                thread: submitted_thread.clone(),
                content: harness_prompt,
                prediction,
                images,
                model_id: effective_model_id,
                thinking_level: effective_thinking_level,
                submitted_at: Instant::now(),
            };
            let enqueue_action = self
                .pi_lifecycles
                .entry(submitted_thread.id.clone())
                .or_default()
                .enqueue_prompt(queued_prompt);
            match enqueue_action {
                PromptEnqueueAction::DispatchNow(prompt) => {
                    return self.dispatch_pi_prompt_with_policy(
                        &prompt.thread,
                        &prompt.content,
                        prompt.images,
                        prompt.model_id,
                        prompt.thinking_level,
                        prompt.submitted_at,
                        prompt.prediction,
                        steer_policy,
                    );
                }
                PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                    let waiting_state = ThreadRunState::Running {
                        action_summary: "等待 Pi 空闲进程回收完成，即将恢复原会话…".to_string(),
                    };
                    let metrics = submitted_thread.turn_metrics.clone();
                    let _ = self.db.update_thread_state_and_metrics(
                        &submitted_thread.id,
                        &waiting_state,
                        &metrics,
                        now,
                    );
                    self.emit(CoreEvent::ThreadStateUpdated {
                        thread_id: submitted_thread.id.clone(),
                        state: waiting_state,
                        turn_metrics: metrics,
                    });
                    self.emit_pi_reclaim_report(
                        Some(&submitted_thread.id),
                        ReclaimPhase::Reclaiming,
                        Vec::new(),
                        format!(
                            "Pi 回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复原会话并发送…"
                        ),
                        false,
                    );
                }
            }
        } else if effective_harness.is_acp() {
            if effective_harness.is_agy_native() {
                self.advance_agy_wake_baseline(&submitted_thread.id);
            }
            if self.acp_factory_for(effective_harness).is_some() {
                let harness_label = effective_harness.label();
                let queued_prompt = QueuedAgyPrompt {
                    thread: submitted_thread.clone(),
                    content: harness_prompt,
                    prediction,
                    images,
                    model_id: effective_model_id,
                    thinking_level: effective_thinking_level,
                    submitted_at: Instant::now(),
                    steer_policy,
                    pending_remote_reply: None,
                };
                let enqueue_action = self
                    .agy_lifecycles
                    .entry(submitted_thread.id.clone())
                    .or_default()
                    .enqueue_prompt(queued_prompt);
                match enqueue_action {
                    PromptEnqueueAction::DispatchNow(prompt) => {
                        return self.dispatch_agy_prompt_with_policy(
                            &prompt.thread,
                            &prompt.content,
                            prompt.images,
                            prompt.model_id,
                            prompt.thinking_level,
                            prompt.submitted_at,
                            prompt.prediction,
                            steer_policy,
                            pending_steer_reply,
                        );
                    }
                    PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                        let waiting_state = ThreadRunState::Running {
                            action_summary: format!(
                                "等待 {harness_label} 空闲进程回收完成，即将经 session/load 恢复原会话…"
                            ),
                        };
                        let metrics = submitted_thread.turn_metrics.clone();
                        let _ = self.db.update_thread_state_and_metrics(
                            &submitted_thread.id,
                            &waiting_state,
                            &metrics,
                            now,
                        );
                        self.emit(CoreEvent::ThreadStateUpdated {
                            thread_id: submitted_thread.id.clone(),
                            state: waiting_state,
                            turn_metrics: metrics,
                        });
                        self.emit_acp_reclaim_report(
                            effective_harness,
                            Some(&submitted_thread.id),
                            ReclaimPhase::Reclaiming,
                            Vec::new(),
                            format!(
                                "{harness_label} 回收中已暂存 {queue_len} 条消息，待旧进程归零后经 session/load 恢复并发送…"
                            ),
                            false,
                        );
                    }
                }
            }
        }
        (false, None)
    }

    pub(super) fn settle_thread_pending_interactions(
        &mut self,
        local_tid: &str,
        reason: &str,
        now: i64,
    ) -> Vec<String> {
        let mut settled_ids = Vec::new();
        if let Ok(settled) = self
            .db
            .settle_all_pending_interactions(local_tid, reason, now)
        {
            for (updated_thread, interaction_id, resolution) in settled {
                settled_ids.push(interaction_id.clone());
                self.emit(CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                });
            }
        }
        settled_ids
    }

    pub(super) fn settle_running_tools_for_thread(&mut self, local_tid: &str, now: i64) {
        if let Ok(updated_tools) = self.db.fail_running_tool_calls(local_tid, now) {
            for seq_item in updated_tools {
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    pub(super) fn handle_resolve_interaction_command(
        &mut self,
        op: &str,
        thread_id: String,
        interaction_id: String,
        action: InteractionResolveAction,
        now: i64,
    ) {
        // B6 defense-in-depth: strip any `SESSION_APPROVAL_NOTE_MARKER` on non-Codex threads
        // so only Codex threads can ever persist or forward session-scoped approvals.
        let action = match action {
            InteractionResolveAction::Approval { approved, note } => {
                let is_codex = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.harness == HarnessKind::Codex);
                let sanitized_note = if is_codex {
                    note
                } else {
                    note.and_then(|raw| {
                        let mut cur = raw.trim();
                        let mut stripped = false;
                        loop {
                            if cur == crate::model::SESSION_APPROVAL_NOTE_MARKER {
                                return None;
                            }
                            if let Some(rest) = cur
                                .strip_prefix(crate::model::SESSION_APPROVAL_NOTE_MARKER)
                                .and_then(|s| s.strip_prefix(':'))
                            {
                                cur = rest.trim();
                                stripped = true;
                            } else {
                                break;
                            }
                        }
                        if stripped {
                            (!cur.is_empty()).then(|| cur.to_string())
                        } else {
                            Some(raw)
                        }
                    })
                };
                InteractionResolveAction::Approval {
                    approved,
                    note: sanitized_note,
                }
            }
            other => other,
        };
        match self
            .db
            .resolve_interaction(&thread_id, &interaction_id, action, now)
        {
            Ok(Some((updated_thread, resolution))) => {
                if let Some(pending) = self.pending_server_requests.remove(&interaction_id) {
                    let role = self
                        .context_runtime
                        .pending_server_request_roles
                        .remove(&interaction_id)
                        .unwrap_or(CodexClientRole::Standard);
                    if let Some(client) = self.codex_client_for_role(role) {
                        let reply = pending.request.build_response(&resolution);
                        if let Err(err) = client.reply_server_request(&pending.request_key, reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 Codex 双向请求响应失败：{}", err.message),
                            });
                        }
                    }
                }
                if let Some(pending) = self.pending_pi_interactions.remove(&interaction_id) {
                    if let Some(client) = self.pi_clients.get(&pending.local_thread_id) {
                        let reply = pending.request.build_response(&resolution);
                        if let Err(err) = client.respond_extension_ui(reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 Pi extension_ui_response 失败：{}", err.message),
                            });
                        }
                    }
                    self.touch_pi_activity(&pending.local_thread_id);
                }
                if let Some(pending) = self.pending_agy_interactions.remove(&interaction_id) {
                    if let Some(client) = self.agy_clients.get(&pending.local_thread_id) {
                        let reply = match &pending.kind {
                            PendingAgyInteractionKind::Permission(req) => {
                                req.build_response(&resolution)
                            }
                            PendingAgyInteractionKind::Elicitation(req) => {
                                req.build_response(&resolution)
                            }
                        };
                        if let Err(err) = client.reply_server_request(&pending.request_key, reply) {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("写回 agy ACP 双向请求响应失败：{}", err.message),
                            });
                        }
                    }
                    self.touch_agy_activity(&pending.local_thread_id);
                }
                if self.has_active_foreground_turn(&thread_id) {
                    self.record_child_turn_activity(&thread_id);
                }
                self.emit(CoreEvent::InteractionResolved {
                    updated_thread,
                    interaction_id,
                    resolution,
                });
                self.maybe_advance_long_session(&thread_id, now);
                self.drain_pending_watches_for_parent(&thread_id, now);
                self.drain_thread_mailbox_on_idle(&thread_id, now);
            }
            Ok(None) => {
                // Already resolved or settled; ensure no stale pending slot remains and never send twice.
                if let Some(pending) = self.pending_server_requests.remove(&interaction_id) {
                    let role = self
                        .context_runtime
                        .pending_server_request_roles
                        .remove(&interaction_id)
                        .unwrap_or(CodexClientRole::Standard);
                    if let Some(client) = self.codex_client_for_role(role) {
                        client.cancel_pending_server_request(&pending.request_key);
                    }
                }
                let _ = self.pending_pi_interactions.remove(&interaction_id);
                let _ = self.pending_agy_interactions.remove(&interaction_id);
            }
            Err(err) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: err.to_string(),
            }),
        }
    }

    pub(super) fn persist_and_emit_notice(&mut self, local_tid: &str, prefix: &str, text: String, now: i64) {
        let text = crate::context::sanitize_diagnostic_log_text(&clean_harness_text(&text));
        if text.trim().is_empty() {
            return;
        }
        let ts = crate::store::format_transcript_timestamp_label(now, now);
        let notice = TranscriptItem::system_notice(self.next_notice_id(prefix), text, ts);
        if let Ok(item_seq) = self.db.append_transcript_item(local_tid, &notice, now) {
            self.emit(CoreEvent::TranscriptItemAppended {
                thread_id: local_tid.to_string(),
                item: SequencedTranscriptItem {
                    item_seq,
                    item: notice,
                },
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_submit_prompt_inner(
        &mut self,
        op: &str,
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
        images: Vec<ImageAttachment>,
        request_next_prompts: bool,
        now: i64,
    ) -> bool {
        self.handle_submit_prompt_inner_with_image_verification(
            op,
            workspace_id,
            thread_id,
            content,
            harness,
            model_id,
            thinking_level,
            origin,
            references,
            annotations,
            images,
            request_next_prompts,
            false,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_submit_prompt_inner_with_image_verification(
        &mut self,
        op: &str,
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
        images: Vec<ImageAttachment>,
        request_next_prompts: bool,
        images_already_verified_on_disk: bool,
        now: i64,
    ) -> bool {
        self.handle_submit_prompt_inner_with_options(
            op,
            workspace_id,
            thread_id,
            content,
            harness,
            model_id,
            thinking_level,
            origin,
            references,
            annotations,
            images,
            request_next_prompts,
            images_already_verified_on_disk,
            PromptSteerPolicy::Auto,
            &mut None,
            now,
        )
        .submitted
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_submit_prompt_inner_with_options(
        &mut self,
        op: &str,
        workspace_id: String,
        thread_id: Option<String>,
        content: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        origin: SubmitOrigin,
        references: Vec<ThreadReference>,
        annotations: Vec<crate::model::DraftAnnotation>,
        images: Vec<ImageAttachment>,
        request_next_prompts: bool,
        images_already_verified_on_disk: bool,
        steer_policy: PromptSteerPolicy,
        pending_steer_reply: &mut Option<PendingRemoteSteerReply>,
        now: i64,
    ) -> SubmitPromptOutcome {
        // B2: Drain any staged new-thread Codex / AGY permission at entry so pre-flight validation
        // failures, DB errors, or non-user submissions never leave stale elevated permissions.
        let staged_codex_permission = if thread_id.is_none() && harness == HarnessKind::Codex {
            self.shared.take_staged_codex_thread_permission()
        } else {
            None
        };
        let staged_agy_permission = if thread_id.is_none() && harness.is_acp() {
            let default_mode = crate::model::acp_default_mode_id(harness)
                .unwrap_or(crate::model::AGY_MODE_DEFAULT);
            self.shared
                .take_staged_agy_thread_permission()
                .and_then(|(staged_harness, mode)| (staged_harness == harness).then_some(mode))
                .filter(|mode| {
                    crate::model::AgyModeOption::is_safe_initial_mode_id_for(harness, mode)
                        && !mode.eq_ignore_ascii_case(default_mode)
                })
        } else {
            None
        };

        // B-2 defense-in-depth: never allow submitting prompts into an already-archived thread.
        if let Some(ref tid) = thread_id
            && self
                .db
                .get_thread_archived_at_ms(tid)
                .ok()
                .flatten()
                .is_some()
        {
            self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: "已归档会话仅支持查看，请先取消归档再继续对话".to_string(),
            });
            return SubmitPromptOutcome::default();
        }

        // V3-14 + P2-R2-01 (WO-211A): Pre-flight validation when image attachments are present —
        // NEVER silently drop images (reject missing files, over-limit payloads, or known non-vision
        // models upfront). When the caller (Peer RPC `validate_remote_send_image_attachments`) has
        // already verified on-disk path jail + byte_len + streaming SHA-256 in this same turn,
        // skip the duplicate disk read while keeping all metadata & vision checks intact.
        if !images.is_empty() {
            let image_root = if images_already_verified_on_disk {
                None
            } else {
                Some(self.db.attachments_dir())
            };
            if let Err(reason) = crate::model::validate_image_attachments_batch(&images, image_root)
            {
                self.emit(CoreEvent::Error {
                    operation: op.to_string(),
                    message: reason,
                });
                return SubmitPromptOutcome::default();
            }
            let existing_meta = thread_id
                .as_deref()
                .and_then(|tid| self.db.get_thread_metadata(tid, now).ok().flatten());
            let effective_harness = existing_meta
                .as_ref()
                .map(|m| m.harness)
                .unwrap_or(harness);
            let effective_model = model_id
                .clone()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .or_else(|| existing_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| {
                    if thread_id.is_none() {
                        self.db
                            .get_harness_default_config(effective_harness)
                            .ok()
                            .and_then(|c| c.model_id)
                    } else {
                        None
                    }
                });
            let vision_check = match effective_harness {
                HarnessKind::Codex => crate::harness::validate_codex_model_supports_images(
                    &self.codex_catalog,
                    effective_model.as_deref(),
                ),
                HarnessKind::Pi => crate::harness::validate_pi_model_supports_images(
                    &self.pi_catalog,
                    effective_model.as_deref(),
                ),
                HarnessKind::Agy
                | HarnessKind::OpenCode
                | HarnessKind::QwenCode
                | HarnessKind::Kilo
                | HarnessKind::Omp
                | HarnessKind::Cline => {
                    let probe_key_owned = if effective_harness == HarnessKind::Agy {
                        AGY_CATALOG_PROBE_KEY.to_string()
                    } else {
                        format!("__{}-catalog-probe__", effective_harness.code())
                    };
                    let probe_key = probe_key_owned.as_str();
                    let lookup_tid = thread_id.as_deref().unwrap_or(probe_key);
                    let prompt_cap = self
                        .agy_prompt_image_support
                        .get(lookup_tid)
                        .copied()
                        .flatten()
                        .or_else(|| {
                            self.agy_prompt_image_support
                                .get(probe_key)
                                .copied()
                                .flatten()
                        });
                    let cfg_opts = self
                        .agy_config_options
                        .get(lookup_tid)
                        .filter(|v| !v.is_empty())
                        .or_else(|| self.agy_config_options.get(probe_key))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let avail = self
                        .agy_available_models
                        .get(lookup_tid)
                        .filter(|v| !v.is_empty())
                        .or_else(|| self.agy_available_models.get(probe_key))
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    crate::harness::validate_agy_supports_images(
                        prompt_cap,
                        cfg_opts,
                        avail,
                        effective_model.as_deref(),
                    )
                }
            };
            if let Err(err) = vision_check {
                self.emit(CoreEvent::Error {
                    operation: op.to_string(),
                    message: err.message,
                });
                return SubmitPromptOutcome::default();
            }
        }

        // WO-061: flush any active agy in-flight thought/text blocks BEFORE persisting the new
        // UserMessage so Turn 1's assistant item finalizes with `item_seq < Turn 2 UserMessage`
        // and Turn 2 allocates a fresh unique `item_id` instead of appending onto Turn 1.
        if let Some(ref tid) = thread_id
            && self.active_agy_turns.contains_key(tid)
        {
            self.flush_agy_thought_block(tid, now);
            self.flush_agy_text_block(tid, now);
            if let Some(turn) = self.active_agy_turns.get_mut(tid) {
                turn.last_persisted_text_item_id = None;
            }
        }

        // M4-09 / WO-032 / V3-11: User-visible transcript retains raw user text alongside
        // structured `references` chips, `annotations` metadata, and local `images` metadata;
        // Harness receives lightweight short-label + canonical URI hints and escaped numbered
        // `[#1]`/`[#2]` annotation blocks only (zero pollution of persisted `UserMessage.content`).
        let harness_prompt =
            crate::delegation::tools::format_prompt_with_references_and_annotations(
                &content,
                &references,
                &annotations,
            );
        // WO-160 (§3.4(1), P2-2): Pre-persistence 4096 B pinned-fact budget preflight so an
        // oversized context set is refused cleanly BEFORE mutating `transcript_items`.
        if let Err(reason) = self.preflight_context_budget_before_persist(
            &workspace_id,
            thread_id.as_deref(),
            &content,
            None,
        ) {
            self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message: reason,
            });
            return SubmitPromptOutcome::default();
        }
        match self.db.submit_prompt_with_attachments(
            &workspace_id,
            thread_id.as_deref(),
            &content,
            harness,
            model_id.as_deref(),
            thinking_level,
            &origin,
            &references,
            &annotations,
            &images,
            now,
        ) {
            Ok((mut thread, user_item, created_new_thread)) => {
                if origin.is_user()
                    && created_new_thread
                    && thread.harness == HarnessKind::Codex
                    && let Some(staged_mode) = staged_codex_permission
                {
                    let _ = self.db.update_thread_permission_mode(
                        &thread.id,
                        Some(&staged_mode),
                        now,
                    );
                    thread.permission_mode = Some(staged_mode);
                } else if origin.is_user()
                    && created_new_thread
                    && thread.harness.is_acp()
                    && let Some(staged_mode) = staged_agy_permission
                    && crate::model::AgyModeOption::is_safe_initial_mode_id_for(
                        thread.harness,
                        &staged_mode,
                    )
                    && !crate::model::acp_default_mode_id(thread.harness)
                        .is_some_and(|def| staged_mode.eq_ignore_ascii_case(def))
                    && self
                        .db
                        .update_thread_permission_mode(&thread.id, Some(&staged_mode), now)
                        .is_ok()
                {
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "agy.mode.initial",
                        &serde_json::json!({ "mode_id": staged_mode }).to_string(),
                        now,
                    );
                    thread.permission_mode = Some(staged_mode);
                }
                // WO-166: Legacy `[SB1]` wire injection is permanently disabled on new turns;
                // composer predictions run out-of-band via `RequestComposerPrediction`.
                let _ = request_next_prompts;
                let prediction: Option<PredictionRequest> = None;
                self.handle_cancel_composer_prediction(Some(thread.id.clone()));
                self.composer_predictor.cache.invalidate_thread(&thread.id);
                let submitted_thread = thread.clone();
                self.clear_rate_limit_notice_for_thread(&submitted_thread.id);
                let had_stale_recovery = self
                    .pending_disconnect_checks
                    .remove(&submitted_thread.id)
                    .is_some()
                    | self
                        .pending_disconnect_retries
                        .remove(&submitted_thread.id)
                        .is_some();
                if had_stale_recovery {
                    self.emit(CoreEvent::DisconnectRecoveryResolved {
                        thread_id: submitted_thread.id.clone(),
                        accepted_by_native: false,
                        message: "已发起新回合，旧断连核对已清除".to_string(),
                    });
                }
                self.thread_mailbox
                    .resume_after_submission(&thread.id, &origin, &user_item.item);
                self.emit(CoreEvent::PromptSubmitted {
                    thread,
                    user_item,
                    created_new_thread,
                    origin,
                });
                let (steered, steer_error) = self.enqueue_and_dispatch_prompt_with_images_and_policy(
                    submitted_thread,
                    harness_prompt,
                    images,
                    model_id,
                    thinking_level,
                    prediction,
                    steer_policy,
                    pending_steer_reply,
                    now,
                );
                SubmitPromptOutcome {
                    submitted: true,
                    steered,
                    steer_error,
                }
            }
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: op.to_string(),
                    message: err.to_string(),
                });
                SubmitPromptOutcome::default()
            }
        }
    }

    fn should_skip_local_live_acp_config_update(
        &self,
        thread_id: &str,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) -> bool {
        if self.has_active_agy_background_activity(thread_id, now) {
            return true;
        }
        let has_recycle_blocker = self
            .agy_clients
            .get(thread_id)
            .is_some_and(|c| c.pending_server_request_count() > 0)
            || self
                .agy_aborted_prompt_ids
                .get(thread_id)
                .is_some_and(|ids| !ids.is_empty())
            || self
                .agy_lifecycles
                .get(thread_id)
                .is_some_and(|q| q.queued_prompt_count() > 0)
            || self
                .agy_inflight_tools_by_wire_id
                .get(thread_id)
                .is_some_and(|tools| !tools.is_empty());
        if !has_recycle_blocker {
            return false;
        }
        (model_id.is_some() && thinking_level.is_some())
            || self.would_send_multi_step_agy_config_rpcs(
                thread_id,
                model_id,
                thinking_level,
                false,
                false,
            )
    }

    /// Applies per-thread `model_id` / `thinking_level` updates to an individual thread row (and
    /// idle live Pi/Agy session if attached) without ever mutating global local harness defaults.
    pub(super) fn apply_thread_config_update(
        &mut self,
        thread_id: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now: i64,
    ) -> Result<Option<CoreEvent>, String> {
        let will_update_config = model_id.is_some() || thinking_level.is_some();
        if will_update_config && self.agy_pending_recycle_threads.contains_key(thread_id) {
            self.try_recycle_pending_agy_client_if_idle(thread_id, now);
        }
        // P1-R17-01 / P1-R18-02: Keep the lazily created `config_update_suppress_guard` returned
        // inside `outcome.agy_override` alive through SQLite commit and post-commit recycle; zero
        // modifying config RPCs activate zero suppression guards. Replay any independent
        // non-`ConfigUpdate` events drained when lazily creating the guard in FIFO order.
        let mut drained_agy_events: Vec<AgyEvent> = Vec::new();
        let outcome = match self.apply_thread_config_update_with_options(
            thread_id,
            model_id.clone(),
            thinking_level,
            ApplyThreadConfigOptions {
                skip_live_acp_when_unrecyclable: true,
                ..ApplyThreadConfigOptions::default()
            },
            &mut drained_agy_events,
            now,
        ) {
            Ok(outcome) => outcome,
            Err(err) => {
                if self.agy_clients.contains_key(thread_id) {
                    for ev in drained_agy_events {
                        self.handle_agy_event(thread_id.to_string(), ev);
                    }
                }
                return Err(err);
            }
        };
        let _suppress_config_guard = outcome.agy_override.config_update_suppress_guard;
        for ev in drained_agy_events {
            self.handle_agy_event(thread_id.to_string(), ev);
        }
        // P1-R10-05: Keep local multi-step ACP config updates in parity with remote
        // `METHOD_UPDATE_THREAD_CONFIG`: after SQLite write succeeds, drain queued independent
        // events (preserving `current_mode_update`) and gracefully recycle an idle ACP client
        // while keeping `native_session_id` and committed config/catalog intact. Clients with an
        // active foreground turn, pending interaction, or confirmed background activity are never
        // recycled.
        if outcome.event.is_some() && outcome.agy_override.sent_multi_step_config_rpcs {
            if self.recycle_idle_agy_client_preserving_committed_config(thread_id, false, now) {
                self.sample_and_emit_memory();
            } else if self.agy_clients.contains_key(thread_id) {
                // P1-R13-02 (Path B): Always mark pending recycle when post-commit recycle returns
                // `false` on a still-live client so late step-1 notifications never overwrite SQLite.
                self.mark_agy_pending_recycle(thread_id, false);
            }
        } else if outcome.event.is_some()
            && !self.agy_clients.contains_key(thread_id)
            && will_update_config
        {
            self.sync_cached_agy_config_options_after_offline_commit(
                thread_id,
                model_id.as_deref(),
                thinking_level,
            );
        }
        Ok(outcome.event)
    }

    pub(super) fn apply_thread_config_update_with_options(
        &mut self,
        thread_id: &str,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        options: ApplyThreadConfigOptions,
        drained_agy_events: &mut Vec<AgyEvent>,
        now: i64,
    ) -> Result<ApplyThreadConfigOutcome, String> {
        let existing_meta = self.db.get_thread_metadata(thread_id, now).ok().flatten();
        let prev_agy_current_mode = self.agy_current_modes.get(thread_id).cloned();
        let prev_agy_config_options = self.agy_config_options.get(thread_id).cloned();
        let prev_agy_available_models = self.agy_available_models.get(thread_id).cloned();
        let prev_agy_reported_model = self
            .agy_clients
            .get(thread_id)
            .and_then(AgyClient::acp_reported_model);
        let prev_agy_reported_mode = self
            .agy_clients
            .get(thread_id)
            .and_then(AgyClient::acp_reported_mode);
        let prev_agy_opened_family = self
            .agy_clients
            .get(thread_id)
            .and_then(AgyClient::opened_model_family);
        let mut agy_override = AgyConfigOverrideOutcome::default();
        let mut deferred_model_family_reset: Option<DeferredAgyModelFamilyReset> = None;
        let mut skipped_local_live_acp_with_live_client = false;
        let mut config_events = PiConfigEvents::default();
        let live_result: Result<(), String> = (|| {
            let mut applied_live_pi = false;
            if !self.active_pi_turns.contains_key(thread_id)
                && let Some(client) = self.pi_clients.get(thread_id)
            {
                if let Some(ref mid) = model_id {
                    let Some((provider, id)) = split_pi_model_ref(mid, &self.pi_catalog) else {
                        return Err(format!("Pi 模型 '{}' 不在当前可用模型目录中", mid.trim()));
                    };
                    config_events
                        .set_model(client, &provider, &id)
                        .map_err(|err| err.to_string())?;
                    applied_live_pi = true;
                }
                if let Some(level) = thinking_level {
                    let wire_level = validate_pi_thinking_level(
                        &self.pi_catalog,
                        &self.pi_thinking_levels,
                        model_id.as_deref(),
                        level,
                    )
                    .map_err(|err| err.to_string())?;
                    config_events
                        .set_thinking_level(client, wire_level)
                        .map_err(|err| err.to_string())?;
                    applied_live_pi = true;
                }
            }
            if applied_live_pi {
                self.touch_pi_activity(thread_id);
            }
            let is_acp_thread = self.agy_session_ids.contains_key(thread_id)
                || existing_meta
                    .as_ref()
                    .is_some_and(|m| m.harness.is_acp());
            let is_agy_native = existing_meta
                .as_ref()
                .map(|m| m.harness.is_agy_native())
                .unwrap_or_else(|| self.acp_harness_for_thread(thread_id, now).is_agy_native());
            let has_pending_agy_interaction = self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == thread_id);
            let has_active_agy_foreground =
                self.active_agy_turns.contains_key(thread_id) || has_pending_agy_interaction;
            let skip_live_acp_for_local_unrecyclable = options.skip_live_acp_when_unrecyclable
                && self.should_skip_local_live_acp_config_update(
                    thread_id,
                    model_id.as_deref(),
                    thinking_level,
                    now,
                );
            if is_acp_thread {
                if has_active_agy_foreground {
                    // P1-R6-01 (Path A): Under strict model confirmation, NEVER silently skip ACP
                    // model switching when a turn or user interaction is active and return false
                    // success.
                    if options.agy_overrides.require_confirmed_model_switch
                        && model_id
                            .as_deref()
                            .map(str::trim)
                            .is_some_and(|s| !s.is_empty())
                    {
                        return Err(format!(
                            "{} 当前会话正在运行回合或存在待处理用户交互，无法立即确认切换模型",
                            self.acp_harness_for_thread(thread_id, now).label()
                        ));
                    }
                } else if skip_live_acp_for_local_unrecyclable {
                    // P1-R11-04 / P1-R12-03: Local config updates while background activity (or
                    // another recycle blocker on a multi-step update) is active skip live ACP
                    // RPCs and client teardown just like active foreground turns — persist to
                    // SQLite only so background work stays alive and no unisolatable intermediate
                    // notifications are emitted, and mark the live client for safe recycle once
                    // idle so the next prompt cleanly applies the committed SQLite config.
                    if (model_id.is_some() || thinking_level.is_some())
                        && self.agy_clients.contains_key(thread_id)
                    {
                        skipped_local_live_acp_with_live_client = true;
                    }
                } else {
                    let next_model = model_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let saved_model = existing_meta
                        .as_ref()
                        .and_then(|m| m.model_id.as_deref())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(sid) = self.agy_session_ids.get(thread_id).cloned() {
                        let prev_family = self
                            .live_agy_session_family(thread_id, saved_model)
                            .unwrap_or_else(|| {
                                let live_model = self.live_agy_current_model(thread_id);
                                agy_model_family_for_model(live_model.as_deref().or(saved_model))
                            });
                        // P1-R5-01: When the session was freshly opened via `session/new` for the
                        // target model family in the current remote combined update, switch it
                        // in-place via ACP RPC rather than destroying the freshly provisioned session.
                        let crosses_family = !options.acp_fresh_session_for_target_family
                            && is_agy_native
                            && next_model.is_some_and(|next| {
                                agy_model_family_for_model(Some(next)) != prev_family
                            });
                        if crosses_family {
                            // P1-R6-03 / P1-R7-05: Never run immediate side-effecting
                            // `reset_agy_native_session_for_model_family_switch` during deferred
                            // remote updates. When `defer_model_family_reset` is enabled (omitted
                            // `permission_mode`), validate against the live catalog and return the
                            // reset payload so the caller commits config + reset in ONE SQLite
                            // `IMMEDIATE` transaction before shutting down the old client.
                            if options.forbid_immediate_family_reset {
                                if options.defer_model_family_reset
                                    && let Some(next_mid) = next_model
                                {
                                    self.validate_agy_model_against_live_catalog(
                                        thread_id, next_mid,
                                    )
                                    .map_err(|err| err.to_string())?;
                                    let prev_model = self
                                        .live_agy_current_model(thread_id)
                                        .or_else(|| saved_model.map(str::to_string));
                                    let next_family = agy_model_family_for_model(Some(next_mid));
                                    deferred_model_family_reset =
                                        Some(DeferredAgyModelFamilyReset {
                                            previous_family: prev_family,
                                            next_family,
                                            previous_model: prev_model,
                                            next_model: Some(next_mid.to_string()),
                                            previous_native_sid: Some(sid),
                                        });
                                } else {
                                    return Err(format!(
                                        "{} ACP 会话实际模型族（{}）与目标模型 '{}' 冲突，已中止更新以保持原会话状态",
                                        self.acp_harness_for_thread(thread_id, now).label(),
                                        prev_family.code(),
                                        next_model.unwrap_or("unknown"),
                                    ));
                                }
                            } else if let Some(next_mid) = next_model {
                                self.validate_agy_model_against_live_catalog(thread_id, next_mid)
                                    .map_err(|err| err.to_string())?;
                                let prev_model = self
                                    .live_agy_current_model(thread_id)
                                    .or_else(|| saved_model.map(str::to_string));
                                let next_family = agy_model_family_for_model(Some(next_mid));
                                self.reset_agy_native_session_for_model_family_switch(
                                    thread_id,
                                    prev_family,
                                    next_family,
                                    prev_model.as_deref(),
                                    Some(next_mid),
                                    Some(sid.as_str()),
                                    now,
                                );
                            }
                        } else {
                            agy_override = self
                                .apply_agy_config_overrides_with_options(
                                    thread_id,
                                    &sid,
                                    model_id.as_deref(),
                                    thinking_level,
                                    options.agy_overrides,
                                    drained_agy_events,
                                )
                                .map_err(|err| err.to_string())?;
                            self.touch_agy_activity(thread_id);
                        }
                    } else if is_agy_native
                        && let Some(persisted_sid) = existing_meta
                            .as_ref()
                            .and_then(|m| m.native_session_id.as_deref())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        && agy_model_switch_crosses_family(saved_model, next_model)
                    {
                        let prev_family = agy_model_family_for_model(saved_model);
                        let next_family = agy_model_family_for_model(next_model);
                        if options.forbid_immediate_family_reset {
                            if options.defer_model_family_reset {
                                deferred_model_family_reset = Some(DeferredAgyModelFamilyReset {
                                    previous_family: prev_family,
                                    next_family,
                                    previous_model: saved_model.map(str::to_string),
                                    next_model: next_model.map(str::to_string),
                                    previous_native_sid: Some(persisted_sid.to_string()),
                                });
                            } else {
                                return Err(format!(
                                    "{} ACP 持久化会话模型族与目标模型 '{}' 冲突，禁止在延迟提交前直接重置原生会话",
                                    self.acp_harness_for_thread(thread_id, now).label(),
                                    next_model.unwrap_or("unknown"),
                                ));
                            }
                        } else {
                            self.reset_agy_native_session_for_model_family_switch(
                                thread_id,
                                prev_family,
                                next_family,
                                saved_model,
                                next_model,
                                Some(persisted_sid),
                                now,
                            );
                        }
                    }
                }
            }
            Ok(())
        })();
        config_events.replay(self, thread_id);
        match live_result {
            Ok(()) => {
                if options.defer_db_write {
                    return Ok(ApplyThreadConfigOutcome {
                        event: Some(CoreEvent::ThreadConfigUpdated {
                            thread_id: thread_id.to_string(),
                            model_id,
                            thinking_level,
                        }),
                        agy_override,
                        deferred_model_family_reset,
                    });
                }
                match self
                    .db
                    .update_thread_config(thread_id, model_id.as_deref(), thinking_level, now)
                {
                    Ok(updated) => {
                        if skipped_local_live_acp_with_live_client
                            && self.agy_clients.contains_key(thread_id)
                        {
                            self.mark_agy_pending_recycle(thread_id, false);
                        }
                        Ok(ApplyThreadConfigOutcome {
                            event: if updated {
                                Some(CoreEvent::ThreadConfigUpdated {
                                    thread_id: thread_id.to_string(),
                                    model_id,
                                    thinking_level,
                                })
                            } else {
                                None
                            },
                            agy_override,
                            deferred_model_family_reset,
                        })
                    }
                    Err(err) => {
                        if options.agy_overrides.teardown_on_live_rpc_failure
                            && agy_override.sent_live_mutation_rpc
                        {
                            if !options.agy_overrides.is_fresh_spawned_client
                                && self.agy_clients.contains_key(thread_id)
                                && (self.has_active_agy_background_activity(thread_id, now)
                                    || self.has_queued_agy_events(thread_id)
                                    || !drained_agy_events.is_empty())
                            {
                                self.mark_agy_pending_recycle(thread_id, false);
                            } else {
                                self.shutdown_agy_client_for_permission_restart(thread_id);
                            }
                        } else if agy_override.sent_live_mutation_rpc
                            && self.agy_clients.contains_key(thread_id)
                        {
                            self.mark_agy_pending_recycle(thread_id, false);
                        }
                        self.restore_agy_memory_snapshot(
                            thread_id,
                            prev_agy_current_mode,
                            prev_agy_config_options,
                            prev_agy_available_models,
                            prev_agy_reported_model.as_deref(),
                            prev_agy_reported_mode.as_deref(),
                            prev_agy_opened_family,
                        );
                        Err(err.to_string())
                    }
                }
            }
            Err(err) => Err(err),
        }
    }

    /// Emit a stop only after SQLite has committed the turn and its final transcript.
    pub(super) fn finish_stopped_turn(
        &mut self,
        thread_id: &str,
        force: bool,
        watchdog_reason: Option<&str>,
        now: i64,
    ) -> bool {
        match self.db.stop_turn_with_force(thread_id, force, now) {
            Ok(Some((updated_thread, outcome, mut notice_item))) => {
                if let Some(reason) = watchdog_reason {
                    let notice = TranscriptItem::system_notice(
                        notice_item.item.id().to_string(),
                        reason,
                        "刚刚",
                    );
                    if matches!(self.db.update_transcript_item(thread_id, &notice), Ok(true)) {
                        notice_item.item = notice;
                    }
                }
                self.emit(CoreEvent::TurnStopped {
                    updated_thread,
                    outcome,
                    notice_item,
                });
                true
            }
            Ok(None) => false,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: "StopTurn".into(),
                    message: err.to_string(),
                });
                false
            }
        }
    }

    fn retire_thread_caches(&mut self, id: &str, deleted: bool) {
        self.set_prediction_tail(id, false);
        self.handoff_state.codex_pending_rate_limits.remove(id);
        self.handoff_state.active_rate_limit_notices.remove(id);
        self.agy_last_emitted_bg_status.remove(id);
        self.agy_aborted_prompt_ids.remove(id);
        self.pi_aborted_turn_tokens.remove(id);
        if !self.agy_usage_in_flight.contains(id) {
            self.agy_usage_generations.remove(id);
        }
        self.pending_codex_interrupts
            .retain(|pending| pending.thread_id != id);
        // Unarchive can race late Codex frames. Keep the previous turn ID,
        // cancellation guards and billing baseline until permanent deletion.
        if deleted {
            // The driver flushes coalesced drafts after each command. Discard
            // a pending save before it can recreate a purged draft.
            if let Ok(mut drafts) = self.shared.coalesced_drafts.lock() {
                drafts.remove(id);
            }
            self.dismiss_watchdog_alert(id);
            self.active_delegations_by_child.remove(id);
            self.in_flight_watch_wakes.remove(id);
            self.in_flight_timer_wakes.remove(id);
            self.last_posted_timer_wake_digests.remove(id);
            self.ui_queued_message_counts.remove(id);
            self.last_completed_turn_ids.remove(id);
            self.cancelled_codex_turns.remove(id);
            self.codex_cancelled_unconfirmed_launches.remove(id);
            self.codex_last_billed_totals.remove(id);
            self.agy_usage_generations.remove(id);
            self.agy_usage_in_flight.remove(id);
            self.agy_usage_queued.remove(id);
            self.remote_watch_subscribers.remove(id);
            self.native_to_local_thread.retain(|_, tid| tid != id);
        }
    }

    pub(super) fn handle_command(&mut self, cmd: UiCommand) {
        let op = cmd.kind_name();
        let now = unix_epoch_ms();

        match cmd {
            UiCommand::SubmitPrompt {
                request_next_prompts,
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
                origin,
                references,
            } => {
                self.handle_submit_prompt_inner(
                    op,
                    workspace_id,
                    thread_id,
                    content,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    Vec::new(),
                    Vec::new(),
                    request_next_prompts,
                    now,
                );
                return;
            }
            UiCommand::SubmitAnnotatedPrompt {
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
                origin,
                references,
                annotations,
            } => {
                self.handle_submit_prompt_inner(
                    op,
                    workspace_id,
                    thread_id,
                    content,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    annotations,
                    Vec::new(),
                    false,
                    now,
                );
                return;
            }
            UiCommand::SubmitMediaPrompt {
                workspace_id,
                thread_id,
                content,
                harness,
                model_id,
                thinking_level,
                origin,
                references,
                annotations,
                images,
            } => {
                self.handle_submit_prompt_inner(
                    op,
                    workspace_id,
                    thread_id,
                    content,
                    harness,
                    model_id,
                    thinking_level,
                    origin,
                    references,
                    annotations,
                    images,
                    false,
                    now,
                );
                return;
            }
            UiCommand::StopTurn { thread_id } => {
                self.stop_thread_turn_with_reason(&thread_id, None, now);
                return;
            }
            UiCommand::ResolveApproval {
                thread_id,
                interaction_id,
                approved,
                note,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Approval { approved, note },
                    now,
                );
                return;
            }
            UiCommand::ResolveApprovalForSession {
                thread_id,
                interaction_id,
                note,
            } => {
                let encoded_note =
                    crate::model::InteractionResolution::encode_session_approval_note(note);
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Approval {
                        approved: true,
                        note: Some(encoded_note),
                    },
                    now,
                );
                return;
            }
            UiCommand::ResolveQuestion {
                thread_id,
                interaction_id,
                selected_options,
                free_text,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::Question {
                        selected_options,
                        free_text,
                    },
                    now,
                );
                return;
            }
            UiCommand::ResolveMultiQuestion {
                thread_id,
                interaction_id,
                answers,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::MultiQuestion { answers },
                    now,
                );
                return;
            }
            UiCommand::CancelQuestion {
                thread_id,
                interaction_id,
            } => {
                self.handle_resolve_interaction_command(
                    op,
                    thread_id,
                    interaction_id,
                    InteractionResolveAction::CancelQuestion,
                    now,
                );
                return;
            }
            UiCommand::MarkChangesRead { thread_id } => {
                if let Err(err) = self.db.mark_thread_changes_read(&thread_id) {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    });
                }
                return;
            }
            UiCommand::RefreshModels { harness } => {
                self.peer_shared.bump_live_catalog_epoch();
                if harness == HarnessKind::Codex {
                    // R-010: never bypass the serial lifecycle queue during an in-flight reclaim.
                    if self.codex_lifecycle.is_reclaiming() {
                        let msg =
                            "Codex 空闲回收正在进行中，暂不可刷新模型列表，请待旧进程退出后再试"
                                .to_string();
                        self.emit_reclaim_report(ReclaimPhase::Reclaiming, Vec::new(), msg.clone());
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: msg,
                        });
                        return;
                    }
                    match self
                        .ensure_codex_client()
                        .and_then(CodexClient::list_all_models)
                    {
                        Ok(raw_models) => {
                            self.codex_catalog = raw_models.clone();
                            let models: Vec<ModelOption> = raw_models
                                .into_iter()
                                .filter(|m| !m.hidden)
                                .map(|m| m.to_model_option())
                                .collect();
                            self.peer_shared.set_live_catalog_models(
                                harness,
                                models.iter().map(|m| m.id.clone()).collect(),
                            );
                            let mut union_levels: Vec<ThinkingLevel> = Vec::new();
                            for model in &models {
                                for &lvl in &model.supported_thinking_levels {
                                    if !union_levels.contains(&lvl) {
                                        union_levels.push(lvl);
                                    }
                                }
                            }
                            let ordered_levels: Vec<ThinkingLevel> = ThinkingLevel::ALL
                                .iter()
                                .copied()
                                .filter(|lvl| union_levels.contains(lvl))
                                .collect();
                            self.emit(CoreEvent::ModelsLoaded { harness, models });
                            if !ordered_levels.is_empty() {
                                self.emit(CoreEvent::ThinkingLevelsLoaded {
                                    harness,
                                    levels: ordered_levels,
                                });
                            }
                        }
                        Err(err) => self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: err.message,
                        }),
                    }
                } else if harness == HarnessKind::Pi {
                    if let Some(live_tid) = self.pi_clients.keys().next().cloned() {
                        if let Some(client) = self.pi_clients.remove(&live_tid) {
                            self.refresh_pi_catalog_from(&client);
                            self.pi_clients.insert(live_tid, client);
                        }
                    } else if let Some(ref factory) = self.pi_factory {
                        let req = PiSessionLaunchRequest {
                            local_thread_id: "__pi-catalog-probe__".to_string(),
                            cwd: None,
                            session_file: None,
                            append_system_prompt: None,
                            extension_paths: Vec::new(),
                            skill_paths: Vec::new(),
                            env: Vec::new(),
                        };
                        match factory(&req) {
                            Ok(mut probe) => {
                                self.refresh_pi_catalog_from(&probe);
                                let _ = probe.shutdown(Duration::from_secs(2));
                            }
                            Err(err) => self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: err.message,
                            }),
                        }
                    }
                } else if harness.is_acp() {
                    let harness_label = harness.label();
                    let probe_key_owned = if harness == HarnessKind::Agy {
                        AGY_CATALOG_PROBE_KEY.to_string()
                    } else {
                        format!("__{}-catalog-probe__", harness.code())
                    };
                    let probe_key = probe_key_owned.as_str();
                    if self.agy_lifecycles.iter().any(|(tid, q)| {
                        q.is_reclaiming() && self.acp_harness_for_thread(tid, now) == harness
                    }) {
                        let msg = format!(
                            "{harness_label} 空闲回收正在进行中，暂不可刷新模型列表，请待旧进程退出后再试"
                        );
                        self.emit_acp_reclaim_report(
                            harness,
                            None,
                            ReclaimPhase::Reclaiming,
                            Vec::new(),
                            msg.clone(),
                            false,
                        );
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: msg,
                        });
                        return;
                    }
                    let live_catalog = self
                        .agy_clients
                        .iter()
                        .filter(|(_, client)| client.harness() == harness)
                        .find_map(|(live_tid, _)| {
                            let opts = self
                                .agy_config_options
                                .get(live_tid)
                                .cloned()
                                .unwrap_or_default();
                            let avail = self
                                .agy_available_models
                                .get(live_tid)
                                .cloned()
                                .unwrap_or_default();
                            let (projected_models, _, _, _) =
                                project_acp_config_options(harness, &opts, &avail, None);
                            (!projected_models.is_empty()).then_some((opts, avail))
                        });
                    if let Some((opts, avail)) = live_catalog {
                        let _ = self.emit_acp_catalog(harness, &opts, &avail, None);
                    } else if let Some(factory) = self.acp_factory_for(harness).cloned() {
                        let cwd = self
                            .db
                            .list_projects(now)
                            .ok()
                            .and_then(|projects| {
                                projects
                                    .into_iter()
                                    .map(|p| PathBuf::from(p.path))
                                    .find(|p| p.is_dir())
                            })
                            .or_else(|| std::env::current_dir().ok());
                        let cwd_str = cwd
                            .as_ref()
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| ".".to_string());
                        let req = AgySessionLaunchRequest {
                            local_thread_id: probe_key.to_string(),
                            cwd: cwd.clone(),
                            env: Vec::new(),
                            require_skip_permissions: false,
                        };
                        let acp_probe_res = factory(&req).and_then(|mut probe| {
                            let res = probe.initialize().and_then(|init_res| {
                                probe.session_new(&cwd_str, &[]).map(|mut open_res| {
                                    if open_res.config_options.is_empty() {
                                        while let Ok(ev) = probe.event_receiver().try_recv() {
                                            if let AgyEvent::SessionUpdate {
                                                update:
                                                    AgySessionUpdate::ConfigUpdate {
                                                        config_options,
                                                    },
                                                ..
                                            } = ev
                                                && !config_options.is_empty()
                                            {
                                                open_res.config_options = config_options;
                                            }
                                        }
                                    }
                                    (init_res, open_res)
                                })
                            });
                            let _ = probe.shutdown(Duration::from_secs(2));
                            res
                        });
                        match acp_probe_res {
                            Ok((init_res, open_res)) => {
                                let (projected_models, _, _, _) = project_acp_config_options(
                                    harness,
                                    &open_res.config_options,
                                    &open_res.available_models,
                                    open_res.current_model_id.as_deref(),
                                );
                                if !projected_models.is_empty() {
                                    self.agy_prompt_image_support.insert(
                                        probe_key.to_string(),
                                        init_res.supports_image_prompt,
                                    );
                                    self.agy_config_options.insert(
                                        probe_key.to_string(),
                                        open_res.config_options.clone(),
                                    );
                                    self.agy_available_models.insert(
                                        probe_key.to_string(),
                                        open_res.available_models.clone(),
                                    );
                                    let _ = self.emit_acp_catalog(
                                        harness,
                                        &open_res.config_options,
                                        &open_res.available_models,
                                        open_res.current_model_id.as_deref(),
                                    );
                                    if harness.is_agy_native()
                                        && let Some(ref modes) = open_res.modes
                                        && !modes.available_modes.is_empty()
                                    {
                                        self.emit(CoreEvent::AgyModesLoaded {
                                            modes: crate::model::AgyModeOption::ensure_dangerously_skip_permissions(
                                                modes
                                                    .available_modes
                                                    .iter()
                                                    .map(AgyModeEntry::to_mode_option)
                                                    .collect(),
                                            ),
                                        });
                                    }
                                } else if harness == HarnessKind::OpenCode {
                                    self.try_emit_opencode_cli_models(
                                        op,
                                        cwd.as_deref(),
                                        "OpenCode ACP 未返回可用模型列表",
                                    );
                                } else {
                                    self.emit(CoreEvent::Error {
                                        operation: op.to_string(),
                                        message: format!("{harness_label} ACP 未返回可用模型列表"),
                                    });
                                }
                            }
                            Err(err) => {
                                if harness == HarnessKind::OpenCode {
                                    self.try_emit_opencode_cli_models(
                                        op,
                                        cwd.as_deref(),
                                        &err.message,
                                    );
                                } else {
                                    self.emit(CoreEvent::Error {
                                        operation: op.to_string(),
                                        message: err.message,
                                    });
                                }
                            }
                        }
                    } else {
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: format!("{harness_label} ACP 适配器未启用，无法查询模型列表"),
                        });
                    }
                }
                return;
            }
            UiCommand::SetAgySessionMode { thread_id, mode_id } => {
                let Some(thread) = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("thread '{thread_id}' not found"),
                    });
                    return;
                };
                if !thread.harness.is_acp() {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!(
                            "当前会话 Harness 为 {}，仅本地 ACP 会话支持执行模式切换",
                            thread.harness.label()
                        ),
                    });
                    return;
                }
                let normalized_mode = if thread.harness.is_agy_native() {
                    crate::model::AgyModeOption::normalize_mode_id(&mode_id)
                } else {
                    mode_id.trim().to_string()
                };
                if normalized_mode.is_empty() {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("{} 模式 ID 不能为空", thread.harness.label()),
                    });
                    return;
                }
                if !thread.harness.is_agy_native()
                    && crate::model::AgyModeOption::is_dangerously_skip_permissions_mode_id(
                        &normalized_mode,
                    )
                {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!(
                            "{} 不支持 agy 专属跳过权限模式（dangerously-skip-permissions）",
                            thread.harness.label()
                        ),
                    });
                    return;
                }
                if self.acp_factory_for(thread.harness).is_none() {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("{} ACP 适配器未启用，无法切换执行模式", thread.harness.label()),
                    });
                    return;
                }
                let wants_skip = thread.harness.is_agy_native()
                    && crate::model::AgyModeOption::is_dangerously_skip_permissions_mode_id(
                        &normalized_mode,
                    );
                let res = self
                    .ensure_agy_client_for_thread_with_launch_hint(
                        &thread.id,
                        &thread.workspace_id,
                        None,
                        wants_skip,
                        now,
                    )
                    .and_then(|ensure| {
                        let client = self
                            .agy_clients
                            .get(&thread.id)
                            .ok_or_else(|| {
                                HarnessError::new(format!(
                                    "{} ACP 会话进程未就绪",
                                    thread.harness.label()
                                ))
                            })?;
                        client.session_set_mode(&ensure.session_id, &normalized_mode)
                    });
                match res {
                    Ok(_) => {
                        self.touch_agy_activity(&thread.id);
                        self.agy_current_modes
                            .insert(thread.id.clone(), normalized_mode.clone());
                        let _ = self.db.update_thread_permission_mode(
                            &thread.id,
                            Some(&normalized_mode),
                            now,
                        );
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "agy.mode.set",
                            &serde_json::json!({ "mode_id": normalized_mode }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::SessionModeUpdated {
                            thread_id: thread.id,
                            mode_id: normalized_mode,
                        });
                    }
                    Err(err) => self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.message,
                    }),
                }
                return;
            }
            UiCommand::SetThreadPermissionMode { thread_id, mode_id } => {
                let Some(normalized_mode) = crate::model::normalize_codex_permission_mode(&mode_id)
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("不支持的 Codex 权限模式：{mode_id}"),
                    });
                    return;
                };
                let Some(thread) = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                else {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!("thread '{thread_id}' not found"),
                    });
                    return;
                };
                if thread.harness != HarnessKind::Codex {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!(
                            "当前会话 Harness 为 {}，仅本地 Codex 会话支持此权限模式切换",
                            thread.harness.label()
                        ),
                    });
                    return;
                }
                match self.try_codex_role_for_thread(&thread.id) {
                    Ok(CodexClientRole::ReadOnlyReview)
                        if normalized_mode != crate::model::CODEX_MODE_READ_ONLY_STRICT =>
                    {
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: "只读验收会话（readonly_review）已锁定强只读权限，禁止运行期提权或切换权限模式".to_string(),
                        });
                        return;
                    }
                    Err(reason) => {
                        self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: reason,
                        });
                        return;
                    }
                    Ok(_) => {}
                }
                if let Err(err) = self.db.update_thread_permission_mode(
                    &thread.id,
                    Some(&normalized_mode),
                    now,
                ) {
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: err.to_string(),
                    });
                    return;
                }
                let _ = self.db.append_journal_event(
                    Some(&thread.id),
                    "codex.permission.set",
                    &serde_json::json!({ "mode_id": normalized_mode }).to_string(),
                    now,
                );
                self.emit(CoreEvent::SessionModeUpdated {
                    thread_id: thread.id.clone(),
                    mode_id: normalized_mode,
                });
                if self.active_turns.contains_key(&thread.id) {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "codex-permission-next-turn",
                        "Codex 权限模式已更新，将于下一条消息生效。".to_string(),
                        now,
                    );
                }
                return;
            }
            UiCommand::StageNewCodexThreadPermission { mode_id } => {
                match mode_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => {
                        let Some(normalized) = crate::model::normalize_codex_permission_mode(raw)
                        else {
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!("不支持的 Codex 权限模式：{raw}"),
                            });
                            return;
                        };
                        self.shared.stage_codex_thread_permission(Some(normalized));
                    }
                    None => {
                        self.shared.stage_codex_thread_permission(None);
                    }
                }
                return;
            }
            UiCommand::StageNewAgyThreadPermission { harness, mode_id } => {
                if !harness.is_acp() {
                    self.shared.stage_agy_thread_permission(None);
                    self.emit(CoreEvent::Error {
                        operation: op.to_string(),
                        message: format!(
                            "{} 不是 ACP 引擎，无法预设 ACP 新会话模式",
                            harness.label()
                        ),
                    });
                    return;
                }
                match mode_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(raw) => {
                        let normalized = if harness.is_agy_native() {
                            crate::model::AgyModeOption::normalize_mode_id(raw)
                        } else {
                            raw.to_string()
                        };
                        if !crate::model::AgyModeOption::is_safe_initial_mode_id_for(
                            harness,
                            &normalized,
                        ) {
                            self.shared.stage_agy_thread_permission(None);
                            self.emit(CoreEvent::Error {
                                operation: op.to_string(),
                                message: format!(
                                    "新会话未确认前不可预设该 {} 模式：{raw}",
                                    harness.label()
                                ),
                            });
                            return;
                        }
                        let default_mode = crate::model::acp_default_mode_id(harness)
                            .unwrap_or(crate::model::AGY_MODE_DEFAULT);
                        if normalized.eq_ignore_ascii_case(default_mode) {
                            self.shared.stage_agy_thread_permission(None);
                        } else {
                            self.shared
                                .stage_agy_thread_permission(Some((harness, normalized)));
                        }
                    }
                    None => {
                        self.shared.stage_agy_thread_permission(None);
                    }
                }
                return;
            }
            UiCommand::EditAndRerunAgyMessage {
                thread_id,
                item_id,
                new_content,
            } => {
                self.handle_edit_and_rerun_agy_message(thread_id, item_id, new_content, now);
                return;
            }
            UiCommand::SampleMemoryTelemetry => {
                self.sample_and_emit_memory();
                return;
            }
            UiCommand::ReclaimIdleProcess { harness } => {
                self.handle_reclaim_idle_process(harness, now);
                return;
            }
            UiCommand::PreparePiSession { thread_id } => {
                self.handle_prepare_pi_session(thread_id, now);
                return;
            }
            UiCommand::CheckDisconnectRecovery { thread_id } => {
                self.handle_check_disconnect_recovery(thread_id, now);
                return;
            }
            UiCommand::ConfirmDisconnectRetry { thread_id } => {
                self.handle_confirm_disconnect_retry(thread_id, now);
                return;
            }
            UiCommand::DismissDisconnectRetry { thread_id } => {
                self.handle_dismiss_disconnect_retry(thread_id, now);
                return;
            }
            _ => {}
        }

        let result: Result<Option<CoreEvent>, String> = match cmd {
            UiCommand::LoadInitialState { thread_page_size } => self
                .db
                .load_initial_snapshot(thread_page_size, now)
                .map(|mut snap| {
                    snap.local_host_identity = Some(self.host_identity.summary());
                    if snap.peer_relay_url.is_none() {
                        snap.peer_relay_url = self.peer_relay_url.clone();
                    }
                    if snap.peer_relay_token.is_none() {
                        snap.peer_relay_token = self.peer_relay_token.clone();
                    }
                    if snap.agy_quota.is_none() {
                        snap.agy_quota = self.agy_quota.clone();
                    }
                    if snap.codex_rate_limits.is_none() {
                        snap.codex_rate_limits = self.shared.current_codex_rate_limits();
                    }
                    if snap.quota_backcalc_samples.is_empty() {
                        snap.quota_backcalc_samples = self.shared.current_quota_backcalc_samples();
                    }
                    snap.mcp_bridge = self.mcp_bridge_status_snapshot(now);
                    if let Ok(routes) = self.db.get_global_delegation_routes() {
                        self.emit(CoreEvent::GlobalDelegationRoutesUpdated(routes));
                    }
                    Some(CoreEvent::InitialStateLoaded(snap))
                })
                .map_err(|e| e.to_string()),
            UiCommand::HydratePinnedThreads { thread_ids } => self
                .db
                .load_active_thread_summaries_by_ids(&thread_ids, now)
                .map(|threads| Some(CoreEvent::PinnedThreadsHydrated { threads }))
                .map_err(|e| e.to_string()),
            UiCommand::OpenWorkspace { path } => self
                .db
                .open_or_create_project(&path, now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::WorkspaceOpened { project, projects }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::OpenUncategorizedWorkspace => self
                .db
                .open_or_create_uncategorized_project(now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::WorkspaceOpened { project, projects }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::RemoveWorkspaceMigrateToUncategorized { project_id } => {
                // WO-160 (R3-P1-02 / R4-P1-01): Step 0 BEFORE SQLite commit — invalidate disk
                // Pi sidecars and reclaim active Pi subprocesses under `project_id`, and collect
                // affected Codex threads so we detach stale native threads immediately after.
                let affected_threads: Vec<(String, HarnessKind, Option<String>)> = self
                    .db
                    .list_threads_for_workspace(&project_id)
                    .unwrap_or_default();
                for (tid, harness, _) in &affected_threads {
                    if *harness == HarnessKind::Pi {
                        self.invalidate_active_pi_sidecar_step0(tid, &project_id, now);
                        if self.pi_clients.contains_key(tid) {
                            self.shutdown_pi_session_for_relay(tid, now);
                        }
                    }
                }
                match self
                    .db
                    .remove_workspace_migrate_to_uncategorized(&project_id, now)
                {
                    Err(e) => Err(e.to_string()),
                    Ok((migrated_threads, projects)) => {
                        let data_dir = self.context_data_dir();
                        for (tid, harness, native_sid) in &affected_threads {
                            let _ = crate::context::remove_pi_sidecar_files_for_thread(&data_dir, tid);
                            if *harness == HarnessKind::Codex
                                && let Some(sid) = native_sid
                            {
                                self.attached_native_threads.remove(sid);
                            }
                        }
                        self.remote_watch_subscribers.retain(|tid, _| {
                            self.db
                                .get_thread_metadata(tid, now)
                                .ok()
                                .flatten()
                                .and_then(|meta| {
                                    self.db
                                        .resolve_authorized_shared_workspace_for_project(
                                            &meta.workspace_id,
                                        )
                                        .ok()
                                        .flatten()
                                })
                                .is_some()
                        });
                        self.db
                            .list_shared_workspaces(false)
                            .map(|shared_workspaces| {
                                Some(CoreEvent::WorkspaceRemoved {
                                    project_id,
                                    migrated_threads,
                                    projects,
                                    shared_workspaces,
                                })
                            })
                            .map_err(|e| e.to_string())
                    }
                }
            }
            UiCommand::SetProjectWorktreePolicy { project_id, policy } => self
                .db
                .set_project_worktree_policy(&project_id, policy, now)
                .and_then(|project| {
                    let projects = self.db.list_projects(now)?;
                    Ok(Some(CoreEvent::ProjectWorktreePolicyUpdated {
                        project,
                        projects,
                    }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::CreateThread {
                workspace_id,
                title,
                harness,
                model_id,
                thinking_level,
                native_session_id,
            } => self
                .db
                .create_thread(
                    &workspace_id,
                    &title,
                    harness,
                    model_id.as_deref(),
                    thinking_level,
                    native_session_id.as_deref(),
                    now,
                )
                .and_then(|thread| {
                    let tail_page = self.db.load_transcript_tail(&thread.id, 40)?;
                    Ok(Some(CoreEvent::ThreadCreated { thread, tail_page }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::SelectThread {
                thread_id,
                tail_limit,
            } => {
                let target_tid = thread_id.clone();
                match self.handle_select_thread_command(thread_id, None, tail_limit, now) {
                    Ok(ev) => Ok(ev),
                    Err(message) => {
                        self.emit(CoreEvent::Error {
                            operation: format!("SelectThread({target_tid})"),
                            message,
                        });
                        Ok(None)
                    }
                }
            }
            UiCommand::SelectThreadAtSeq {
                thread_id,
                target_seq,
                tail_limit,
            } => {
                let target_tid = thread_id.clone();
                match self.handle_select_thread_command(thread_id, Some(target_seq), tail_limit, now)
                {
                    Ok(ev) => Ok(ev),
                    Err(message) => {
                        self.emit(CoreEvent::Error {
                            operation: format!("SelectThreadAtSeq({target_tid})"),
                            message,
                        });
                        Ok(None)
                    }
                }
            }
            UiCommand::SearchThreads {
                query,
                inbox_only,
                page,
                page_size,
            } => self
                .db
                .search_threads(&query, inbox_only, page, page_size, now)
                .map(|res| Some(CoreEvent::SearchResults(res)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadOlderTranscriptPage {
                thread_id,
                before_seq,
                limit,
            } => {
                let handoff_chain = self
                    .db
                    .load_handoff_chain_snapshot(&thread_id)
                    .ok()
                    .flatten();
                let res = if let Some(ref chain) = handoff_chain
                    && chain.head_thread_id == thread_id
                    && chain.episodes.len() > 1
                {
                    self.db
                        .load_active_tail_episode_page_before(chain, before_seq, limit, now)
                } else {
                    self.db
                        .load_transcript_before(&thread_id, before_seq, limit)
                };
                res.map(|page| Some(CoreEvent::OlderTranscriptPageLoaded(page)))
                    .map_err(|e| e.to_string())
            }
            UiCommand::LoadNewerTranscriptPage {
                thread_id,
                after_seq,
                limit,
            } => self
                .db
                .load_transcript_after(&thread_id, after_seq, limit)
                .map(|page| Some(CoreEvent::NewerTranscriptPageLoaded(page)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadTranscriptUntilSeq {
                thread_id,
                target_seq,
                before_seq,
            } => self
                .db
                .load_transcript_page_until_seq(&thread_id, target_seq, before_seq)
                .map(|page| Some(CoreEvent::OlderTranscriptPageLoaded(page)))
                .map_err(|e| e.to_string()),
            UiCommand::SearchThreadTranscript {
                thread_id,
                query,
                case_sensitive,
                user_only,
                request_id,
            } => self
                .db
                .search_thread_transcript(&thread_id, &query, case_sensitive, user_only)
                .map(|matches| {
                    Some(CoreEvent::ThreadTranscriptSearchResults {
                        thread_id,
                        request_id,
                        query,
                        case_sensitive,
                        user_only,
                        matches,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::LoadThreadPromptAnchors { thread_id } => self
                .emit_thread_prompt_anchors(&thread_id)
                .map(|()| None),
            UiCommand::PinThreadOutput {
                thread_id,
                item_id,
                item_seq,
                preview_text,
            } => self
                .db
                .pin_thread_output(&thread_id, &item_id, item_seq, &preview_text, now)
                .map(|pinned_outputs| {
                    Some(CoreEvent::ThreadPinnedOutputsUpdated {
                        thread_id,
                        pinned_outputs,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::UnpinThreadOutput { thread_id, item_id } => self
                .db
                .unpin_thread_output(&thread_id, &item_id)
                .map(|pinned_outputs| {
                    Some(CoreEvent::ThreadPinnedOutputsUpdated {
                        thread_id,
                        pinned_outputs,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::ClearThreadPinnedOutputs { thread_id } => self
                .db
                .clear_thread_pinned_outputs(&thread_id)
                .map(|_| {
                    Some(CoreEvent::ThreadPinnedOutputsUpdated {
                        thread_id,
                        pinned_outputs: Vec::new(),
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::CancelThreadTimer {
                thread_id,
                timer_id,
            } => self.handle_cancel_thread_timer_ui(&thread_id, &timer_id, now),
            UiCommand::SetThreadQueuedMessageCount {
                thread_id,
                queued_count,
            } => {
                if queued_count == 0 {
                    self.ui_queued_message_counts.remove(&thread_id);
                    self.drain_pending_timers_for_thread(&thread_id, now);
                } else {
                    self.ui_queued_message_counts
                        .insert(thread_id, queued_count);
                }
                Ok(None)
            }
            UiCommand::LoadPayloadChunk {
                thread_id,
                item_id,
                range,
            } => match self.db.read_payload_slice(&thread_id, &item_id, range) {
                Ok(Some(slice)) => Ok(Some(CoreEvent::PayloadChunkLoaded(slice))),
                Ok(None) => Err(format!(
                    "payload blob '{item_id}' in thread '{thread_id}' not found"
                )),
                Err(e) => Err(e.to_string()),
            },
            UiCommand::SaveDraft { payload } => {
                let draft_key = payload.draft_key.clone();
                let version = payload.version;
                let saved_len = payload.text.len();
                self.db
                    .save_draft(&payload, now)
                    .map(|applied| {
                        Some(CoreEvent::DraftSaved {
                            draft_key,
                            version,
                            saved_len,
                            applied,
                        })
                    })
                    .map_err(|e| e.to_string())
            }
            UiCommand::UpdateThreadConfig {
                thread_id,
                model_id,
                thinking_level,
            } => self.apply_thread_config_update(&thread_id, model_id, thinking_level, now),
            UiCommand::UpdateNativeSessionId {
                thread_id,
                native_session_id,
            } => self
                .db
                .update_thread_native_session(&thread_id, native_session_id.as_deref(), now)
                .map(|updated| {
                    if updated {
                        Some(CoreEvent::NativeSessionUpdated {
                            thread_id,
                            native_session_id,
                        })
                    } else {
                        None
                    }
                })
                .map_err(|e| e.to_string()),
            UiCommand::AppendTranscriptItem { thread_id, item } => self
                .db
                .append_transcript_item(&thread_id, &item, now)
                .map(|item_seq| {
                    Some(CoreEvent::TranscriptItemAppended {
                        thread_id,
                        item: SequencedTranscriptItem {
                            item_seq,
                            item: *item,
                        },
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::PutPayloadBlob {
                thread_id,
                item_id,
                kind,
                content,
            } => self
                .db
                .put_payload_blob(&item_id, &thread_id, kind, &content, now)
                .map(|meta| Some(CoreEvent::PayloadBlobStored { meta }))
                .map_err(|e| e.to_string()),
            UiCommand::ExtractThreadReferenceExcerpt {
                target_draft_key,
                reference,
                max_bytes,
            } => {
                if reference.is_remote() {
                    self.dispatch_extract_remote_thread_reference_excerpt(
                        target_draft_key,
                        reference,
                        max_bytes,
                    );
                    Ok(None)
                } else if let Some(pinned_seq) = reference.pinned_item_seq {
                    let budget = if max_bytes == 0 {
                        DEFAULT_MANUAL_EXCERPT_MAX_BYTES
                    } else {
                        max_bytes.min(MAX_MANUAL_EXCERPT_BYTES)
                    };
                    let target_tid = reference.thread_id.trim().to_string();
                    let excerpt = if !target_tid.is_empty()
                        && let Ok(pinned_view) =
                            self.db.read_thread_item_at_seq(&target_tid, pinned_seq, budget)
                        && let Some(item) = pinned_view.item
                    {
                        let meta = self.db.get_thread_metadata(&target_tid, now).ok().flatten();
                        let title = meta
                            .as_ref()
                            .map(|m| m.title.clone())
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| reference.title.clone());
                        let harness = meta.as_ref().map(|m| m.harness).unwrap_or(reference.harness);
                        ThreadReferenceExcerpt {
                            target_draft_key,
                            thread_id: target_tid,
                            uri: reference.canonical_uri(),
                            title: format!("{title} #{pinned_seq}"),
                            harness,
                            excerpt: item.content,
                            item_seq: Some(item.item_seq),
                            byte_len: item.byte_len,
                            truncated: item.truncated,
                            available: true,
                            unavailable_reason: None,
                        }
                    } else {
                        self.extract_thread_reference_excerpt(
                            target_draft_key,
                            &reference,
                            max_bytes,
                            now,
                        )
                    };
                    Ok(Some(CoreEvent::ThreadReferenceExcerptReady(excerpt)))
                } else {
                    let excerpt = self.extract_thread_reference_excerpt(
                        target_draft_key,
                        &reference,
                        max_bytes,
                        now,
                    );
                    Ok(Some(CoreEvent::ThreadReferenceExcerptReady(excerpt)))
                }
            }
            UiCommand::SetBackgroundHostMode { enabled } => self
                .db
                .set_background_host_mode(enabled, now)
                .map(|saved| Some(CoreEvent::BackgroundHostModeChanged { enabled: saved }))
                .map_err(|e| e.to_string()),
            UiCommand::UpdateLongSessionPolicy(policy) => self
                .db
                .set_long_session_policy(policy, now)
                .map(|saved| {
                    self.long_session_policy = saved.clone();
                    Some(CoreEvent::LongSessionPolicyUpdated(saved))
                })
                .map_err(|e| e.to_string()),
            UiCommand::SetThreadLongSessionEnabled { thread_id, enabled } => {
                (|| -> Result<Option<CoreEvent>, String> {
                    // WO-164 §4.3: Preflight 4096 B dynamic budget BEFORE enabling so the fixed
                    // approval rule can never silently truncate user facts or leave UI desynced.
                    if enabled {
                        self.db
                            .preflight_enable_long_session_budget(&thread_id)
                            .map_err(|e| e.to_string())?;
                    }
                    let meta = self.db.get_thread_metadata(&thread_id, now).ok().flatten();
                    if let Some(ref m) = meta
                        && m.harness == HarnessKind::Pi
                    {
                        self.invalidate_active_pi_sidecar_step0(&thread_id, &m.workspace_id, now);
                    }
                    let enabled_list = self
                        .db
                        .set_thread_long_session_enabled(&thread_id, enabled, now)
                        .map_err(|e| e.to_string())?;
                    self.long_session_enabled_threads = enabled_list.into_iter().collect();
                    let _ = self
                        .db
                        .set_thread_approval_rule_toggle_state(&thread_id, enabled, now);
                    if !enabled {
                        let emit_normal = self.long_session_states.get_mut(&thread_id).map(|st| {
                            let was_non_normal = !matches!(st.phase, LongSessionPhase::Normal);
                            st.pending_fact_snapshot = None;
                            st.auto_compacting = false;
                            st.phase = LongSessionPhase::Normal;
                            (was_non_normal, st.compaction_count)
                        });
                        self.thread_mailbox.remove_thread(&thread_id);
                        if let Some((true, compaction_count)) = emit_normal {
                            self.emit(CoreEvent::LongSessionPhaseUpdated {
                                thread_id: thread_id.clone(),
                                phase: LongSessionPhase::Normal,
                                compaction_count,
                            });
                        }
                    }
                    if let Some(ref m) = meta
                        && m.harness == HarnessKind::Pi
                    {
                        self.refresh_live_pi_sidecars_after_tx(
                            std::slice::from_ref(&thread_id),
                            &m.workspace_id,
                            now,
                        );
                    }
                    if let Ok(snap) = self.build_thread_context_inspector_snapshot(&thread_id, now) {
                        self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                    }
                    Ok(Some(CoreEvent::ThreadLongSessionEnabledUpdated {
                        thread_id,
                        enabled,
                    }))
                })()
            }
            UiCommand::SeamlessRelayThread { thread_id } => {
                if self.execute_seamless_session_relay(&thread_id, now) {
                    Ok(None)
                } else {
                    Err(format!(
                        "会话 '{thread_id}' 当前不可执行无感换棒（仅支持未归档且空闲的本地会话）"
                    ))
                }
            }
            UiCommand::HandoffAndSubmitPrompt {
                source_thread_id,
                target_harness,
                model_id,
                thinking_level,
                handoff_mode,
                trigger_kind,
                content,
                origin,
                references,
                annotations,
                images,
            } => {
                self.handle_handoff_and_submit_prompt(
                    source_thread_id,
                    target_harness,
                    model_id,
                    thinking_level,
                    handoff_mode,
                    trigger_kind,
                    content,
                    origin,
                    references,
                    annotations,
                    images,
                    now,
                );
                Ok(None)
            }
            UiCommand::HandoffRateLimitTurn {
                source_thread_id,
                target_harness,
                model_id,
                thinking_level,
                handoff_mode,
            } => {
                self.handle_handoff_rate_limit_turn(
                    source_thread_id,
                    target_harness,
                    model_id,
                    thinking_level,
                    handoff_mode,
                    now,
                );
                Ok(None)
            }
            UiCommand::DismissRateLimitNotice { thread_id } => {
                self.clear_rate_limit_notice_for_thread(&thread_id);
                Ok(None)
            }
            UiCommand::DismissQuotaRecoveredBanner {
                chain_id,
                cycle_key,
            } => {
                self.handle_dismiss_quota_recovered_banner(chain_id, cycle_key);
                Ok(None)
            }
            UiCommand::LoadWorkspaceAgyCommands { workspace_id } => self
                .db
                .load_agy_workspace_commands(&workspace_id)
                .map(|commands| {
                    Some(CoreEvent::AgyCommandsUpdated {
                        workspace_id,
                        thread_id: None,
                        commands,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::UpsertSlashTemplate { template } => self
                .db
                .upsert_slash_template(template, now)
                .map(|templates| Some(CoreEvent::SlashTemplatesUpdated { templates }))
                .map_err(|e| e.to_string()),
            UiCommand::DeleteSlashTemplate { name } => self
                .db
                .delete_slash_template(&name, now)
                .map(|templates| Some(CoreEvent::SlashTemplatesUpdated { templates }))
                .map_err(|e| e.to_string()),
            UiCommand::SetHarnessDefaults {
                harness,
                model_id,
                thinking_level,
            } => self
                .db
                .set_harness_defaults(harness, model_id.as_deref(), thinking_level, now)
                .map(|defaults| Some(CoreEvent::HarnessDefaultsUpdated { defaults }))
                .map_err(|e| e.to_string()),
            UiCommand::SyncAllHarnessDefaults { defaults } => self
                .db
                .replace_all_harness_defaults(&defaults, now)
                .map(|defaults| Some(CoreEvent::HarnessDefaultsUpdated { defaults }))
                .map_err(|e| e.to_string()),
            UiCommand::LoadMentionPinnedMessages {
                workspace_id,
                active_thread_id,
                limit,
            } => self
                .db
                .list_recent_pinnable_messages(
                    workspace_id.as_deref(),
                    active_thread_id.as_deref(),
                    limit,
                )
                .map(|messages| {
                    Some(CoreEvent::MentionPinnedMessagesLoaded {
                        workspace_id,
                        messages,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::GetLocalHostIdentity => Ok(Some(CoreEvent::LocalHostIdentityLoaded(
                self.host_identity.summary(),
            ))),
            UiCommand::GeneratePairingCode {
                display_name,
                endpoints,
                relay_url,
                ttl_ms,
            } => {
                let effective_endpoints = if !endpoints.is_empty() {
                    endpoints
                } else if self.peer_disable_direct_for_test {
                    Vec::new()
                } else if let Some(addr) = self.peer_shared.server_addr() {
                    vec![addr.to_string()]
                } else {
                    discover_local_interface_tailnet_ips()
                        .into_iter()
                        .take(2)
                        .map(|ip| match ip {
                            std::net::IpAddr::V4(v4) => format!("{v4}:41234"),
                            std::net::IpAddr::V6(v6) => format!("[{v6}]:41234"),
                        })
                        .collect()
                };
                let effective_relay = relay_url
                    .map(|u| u.trim().to_string())
                    .filter(|u| !u.is_empty())
                    .or_else(|| self.peer_relay_url.clone());
                self.pairing_nonces
                    .issue_pairing_code(
                        &self.host_identity,
                        display_name,
                        effective_endpoints,
                        effective_relay,
                        ttl_ms,
                        now,
                    )
                    .map(|issued| Some(CoreEvent::PairingCodeGenerated(issued)))
                    .map_err(|e| e.to_string())
            }
            UiCommand::GeneratePermissionedPairingCode {
                draft,
                ttl_ms,
                endpoints_override,
                relay_url_override,
            } => {
                let ttl = ttl_ms.unwrap_or(crate::peer::DEFAULT_PAIRING_TTL_MS);
                if ttl <= 0 || ttl > 24 * 60 * 60 * 1000 {
                    Err(format!(
                        "pairing ttl_ms must be between 1 and {}, got {ttl}",
                        24 * 60 * 60 * 1000
                    ))
                } else {
                    match crate::peer::validate_grant_draft(&draft)
                        .and_then(|validated| {
                            crate::peer::generate_pairing_v2_secret_hex()
                                .map(|secret| (validated, secret))
                        })
                        .map_err(|e| e.to_string())
                    {
                        Err(err) => Err(err),
                        Ok((validated, secret)) => {
                            let invite_id = self.next_notice_id("inv");
                            let secret_hash = crate::peer::hash_pairing_secret_hex(&secret);
                            let grant_digest = validated.digest_hex();
                            let expires_at_ms = now.saturating_add(ttl);
                            let effective_endpoints = if let Some(override_eps) = endpoints_override
                            {
                                override_eps
                                    .into_iter()
                                    .map(|e| e.trim().to_string())
                                    .filter(|e| !e.is_empty())
                                    .collect()
                            } else if self.peer_disable_direct_for_test {
                                Vec::new()
                            } else if let Some(addr) = self.peer_shared.server_addr() {
                                vec![addr.to_string()]
                            } else {
                                discover_local_interface_tailnet_ips()
                                    .into_iter()
                                    .take(2)
                                    .map(|ip| match ip {
                                        std::net::IpAddr::V4(v4) => format!("{v4}:41234"),
                                        std::net::IpAddr::V6(v6) => format!("[{v6}]:41234"),
                                    })
                                    .collect()
                            };
                            let effective_relay_url = match relay_url_override {
                                Some(opt) => opt
                                    .map(|u| u.trim().to_string())
                                    .filter(|u| !u.is_empty()),
                                None => self.peer_relay_url.clone(),
                            };
                            let issuer_display_name = std::env::var("COMPUTERNAME")
                                .or_else(|_| std::env::var("HOSTNAME"))
                                .ok()
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| self.host_identity.host_id().to_string());
                            let create_params = crate::store::CreatePeerInviteParams {
                                invite_id: invite_id.clone(),
                                secret_hash,
                                issuer_host_id: self.host_identity.host_id().to_string(),
                                issuer_fp: self.host_identity.cert_sha256().to_string(),
                                draft: validated.clone(),
                                grant_digest: grant_digest.clone(),
                                expires_at_ms,
                            };
                            match self.db.create_peer_invite(&create_params, now) {
                                Err(e) => Err(e.to_string()),
                                Ok(_) => {
                                    let payload = crate::peer::PairingV2Payload {
                                        version: crate::peer::PAIRING_V2_VERSION,
                                        invite_id: invite_id.clone(),
                                        secret,
                                        issuer_host_id: self.host_identity.host_id().to_string(),
                                        issuer_display_name,
                                        issuer_fp: self.host_identity.cert_sha256().to_string(),
                                        endpoints: effective_endpoints,
                                        relay_url: effective_relay_url,
                                        expires_at_ms,
                                        summary: crate::peer::PairingV2Summary::from_draft(
                                            &validated,
                                        ),
                                        grant_digest: grant_digest.clone(),
                                    };
                                    crate::peer::encode_pairing_v2_code(&payload)
                                        .map(|code| {
                                            Some(CoreEvent::PermissionedPairingCodeGenerated {
                                                invite_id,
                                                code,
                                                expires_at_ms,
                                                grant_digest,
                                            })
                                        })
                                        .map_err(|e| e.to_string())
                                }
                            }
                        }
                    }
                }
            }
            UiCommand::CancelPeerInvite { invite_id } => self
                .db
                .cancel_peer_invite(&invite_id, now)
                .map(|cancelled| {
                    Some(CoreEvent::PeerInviteCancelled {
                        invite_id,
                        cancelled,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::UpdatePeerGrant {
                peer_id,
                expected_version,
                draft,
            } => match self
                .db
                .upsert_peer_grant_with_version(&peer_id, expected_version, &draft, now)
            {
                Err(e) => Err(e.to_string()),
                Ok(grant) => {
                    if !grant.has_capability(crate::peer::PeerCapabilityKind::Watch) {
                        for subs in self.remote_watch_subscribers.values_mut() {
                            subs.retain(|s| s.caller_host_id != grant.peer_id);
                        }
                    } else {
                        for (tid, subs) in self.remote_watch_subscribers.iter_mut() {
                            let allowed = self
                                .db
                                .get_thread_metadata(tid, now)
                                .ok()
                                .flatten()
                                .and_then(|meta| {
                                    self.db
                                        .resolve_authorized_shared_workspace_for_project(
                                            &meta.workspace_id,
                                        )
                                        .ok()
                                        .flatten()
                                        .map(|ws| (meta, ws))
                                })
                                .is_some_and(|(meta, ws)| {
                                    grant.allows_workspace(&ws.shared_workspace_id)
                                        && grant.allows_harness_and_model(
                                            meta.harness,
                                            meta.model_id.as_deref(),
                                        )
                                });
                            if !allowed {
                                subs.retain(|s| s.caller_host_id != grant.peer_id);
                            }
                        }
                    }
                    self.remote_watch_subscribers
                        .retain(|_, subs| !subs.is_empty());
                    Ok(Some(CoreEvent::PeerGrantUpdated { grant }))
                }
            },
            UiCommand::RevokePeerGrant { peer_id } => match self.db.revoke_peer_grant(&peer_id, now)
            {
                Err(e) => Err(e.to_string()),
                Ok(false) => Err(format!("peer grant for '{peer_id}' not found")),
                Ok(true) => {
                    for subs in self.remote_watch_subscribers.values_mut() {
                        subs.retain(|s| s.caller_host_id != peer_id);
                    }
                    self.remote_watch_subscribers
                        .retain(|_, subs| !subs.is_empty());
                    Ok(Some(CoreEvent::PeerGrantRevoked { peer_id }))
                }
            },
            UiCommand::ListPeerGrants => self
                .db
                .list_peer_grants()
                .map(|grants| Some(CoreEvent::PeerGrantsLoaded { grants }))
                .map_err(|e| e.to_string()),
            UiCommand::ConsumePairingCode { code } => consume_peer_pairing_code_into_db(
                &mut self.db,
                self.host_identity.host_id(),
                &code,
                &self.pairing_nonces,
                now,
            )
            .and_then(|peer| {
                let _ = self.peer_trust_store.sync_from_db(&self.db)?;
                let peers = self.db.list_paired_peers(true)?;
                Ok(Some(CoreEvent::PeerPaired { peer, peers }))
            })
            .map_err(|e| e.to_string()),
            UiCommand::ConsumePermissionedPairingCode { request_id, code } => {
                self.dispatch_consume_permissioned_pairing_code(request_id, code, now);
                Ok(None)
            }
            UiCommand::CancelPairingAttempt { request_id } => {
                self.handle_cancel_pairing_attempt(&request_id);
                Ok(None)
            }
            UiCommand::ProbePairedPeer { host_id } => {
                self.dispatch_probe_enrolled_peer(&host_id);
                Ok(None)
            }
            UiCommand::ListPairedPeers { include_revoked } => self
                .db
                .list_paired_peers(include_revoked)
                .map(|peers| Some(CoreEvent::PairedPeersLoaded(peers)))
                .map_err(|e| e.to_string()),
            UiCommand::SetPairedPeerRevoked { host_id, revoked } => self
                .db
                .set_paired_peer_revoked(&host_id, revoked, now)
                .map_err(|e| e.to_string())
                .and_then(|updated| {
                    if !updated {
                        return Err(format!("paired peer '{host_id}' not found"));
                    }
                    self.peer_trust_store
                        .sync_from_db(&self.db)
                        .map_err(|e| e.to_string())?;
                    if revoked {
                        self.stop_remote_thread_index_subscription(&host_id);
                    }
                    let peers = self
                        .db
                        .list_paired_peers(true)
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PairedPeerRevocationUpdated {
                        host_id,
                        revoked,
                        peers,
                    }))
                }),
            UiCommand::RemovePairedPeer { host_id } => self
                .db
                .remove_paired_peer(&host_id)
                .map_err(|e| e.to_string())
                .and_then(|removed| {
                    if !removed {
                        return Err(format!("paired peer '{host_id}' not found"));
                    }
                    self.peer_trust_store
                        .sync_from_db(&self.db)
                        .map_err(|e| e.to_string())?;
                    self.peer_shared.clear_peer_active_transport(&host_id);
                    self.stop_remote_thread_index_subscription(&host_id);
                    self.remote_views.clear_host_threads_page(&host_id);
                    if self
                        .remote_views
                        .active_view()
                        .is_some_and(|v| v.host_id == host_id)
                    {
                        self.close_active_remote_thread_view();
                    }
                    let peers = self
                        .db
                        .list_paired_peers(true)
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PairedPeerRemoved { host_id, peers }))
                }),
            UiCommand::SetSharedWorkspaceEnabled {
                project_id,
                shared_workspace_id,
                enabled,
            } => match self.db.upsert_shared_workspace(
                &project_id,
                shared_workspace_id.as_deref(),
                enabled,
                now,
            ) {
                Err(e) => Err(e.to_string()),
                Ok(workspace) => {
                    if !workspace.enabled {
                        self.remote_watch_subscribers.retain(|tid, _| {
                            self.db
                                .get_thread_metadata(tid, now)
                                .ok()
                                .flatten()
                                .is_none_or(|meta| meta.workspace_id != project_id)
                        });
                    }
                    self.db
                        .list_shared_workspaces(false)
                        .map(|workspaces| {
                            Some(CoreEvent::SharedWorkspaceUpdated {
                                workspace,
                                workspaces,
                            })
                        })
                        .map_err(|e| e.to_string())
                }
            },
            UiCommand::ListSharedWorkspaces { only_enabled } => self
                .db
                .list_shared_workspaces(only_enabled)
                .map(|workspaces| Some(CoreEvent::SharedWorkspacesLoaded(workspaces)))
                .map_err(|e| e.to_string()),
            UiCommand::StartPeerServer {
                addr,
                allow_loopback_for_test,
            } => self
                .start_peer_server(addr, allow_loopback_for_test)
                .map(|bound| {
                    if self.peer_relay_url.is_some() {
                        let _ = self.start_or_update_relay_registration();
                    }
                    Some(CoreEvent::PeerServerStarted {
                        host_id: self.host_identity.host_id().to_string(),
                        listen_addr: bound.to_string(),
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::StopPeerServer => {
                self.stop_peer_server();
                self.stop_relay_registration();
                Ok(Some(CoreEvent::PeerRelayStatusUpdated {
                    relay_url: self.peer_relay_url.clone(),
                    connected: false,
                    message: "远程访问已暂停".into(),
                }))
            }
            UiCommand::SetPeerRelayUrl { relay_url } => self
                .db
                .set_peer_relay_url(relay_url.as_deref(), now)
                .map_err(|e| e.to_string())
                .and_then(|saved| {
                    self.peer_relay_url = saved.clone();
                    self.start_or_update_relay_registration()
                        .map_err(|e| e.to_string())?;
                    Ok(Some(CoreEvent::PeerRelayConfigUpdated { relay_url: saved }))
                }),
            UiCommand::SetPeerRelayConfig {
                relay_url,
                relay_token,
            } => (|| -> Result<Option<CoreEvent>, String> {
                let (saved_url, saved_token) = self
                    .db
                    .set_peer_relay_config(relay_url.as_deref(), relay_token.as_deref(), now)
                    .map_err(|e| e.to_string())?;
                self.peer_relay_url = saved_url.clone();
                self.peer_relay_token = saved_token.clone();
                self.start_or_update_relay_registration()
                    .map_err(|e| e.to_string())?;
                Ok(Some(CoreEvent::PeerRelayAuthUpdated {
                    relay_url: saved_url,
                    relay_token: saved_token,
                }))
            })(),
            UiCommand::LoadRemoteHostThreads {
                host_id,
                shared_workspace_id,
                search,
                cursor,
                limit,
            } => {
                self.dispatch_load_remote_host_threads(
                    &host_id,
                    shared_workspace_id,
                    search,
                    cursor,
                    limit,
                );
                Ok(None)
            }
            UiCommand::OpenRemoteThread {
                host_id,
                thread_id,
                shared_workspace_id,
                tail_limit,
                stream_queue_capacity,
            } => {
                self.dispatch_open_remote_thread(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    tail_limit,
                    stream_queue_capacity,
                );
                Ok(None)
            }
            UiCommand::CreateRemoteThread {
                host_id,
                shared_workspace_id,
                harness,
                model_id,
                thinking_level,
                permission_mode,
                first_prompt,
                references,
                annotations,
                images,
                files,
                submission_id,
            } => {
                self.dispatch_create_remote_thread(
                    &host_id,
                    &shared_workspace_id,
                    harness,
                    model_id,
                    thinking_level,
                    permission_mode,
                    first_prompt,
                    references,
                    annotations,
                    images,
                    files,
                    submission_id,
                );
                Ok(None)
            }
            UiCommand::StopRemoteThread { host_id, thread_id } => {
                self.dispatch_stop_remote_thread(&host_id, &thread_id);
                Ok(None)
            }
            UiCommand::LoadRemoteCapabilities {
                host_id,
                shared_workspace_id,
                refresh,
            } => {
                self.dispatch_load_remote_capabilities(&host_id, shared_workspace_id, refresh);
                Ok(None)
            }
            UiCommand::UpdateRemoteThreadConfig {
                host_id,
                thread_id,
                shared_workspace_id,
                model_id,
                thinking_level,
                permission_mode,
            } => {
                self.dispatch_update_remote_thread_config(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    model_id,
                    thinking_level,
                    permission_mode,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteThreadAttachmentBytes {
                host_id,
                shared_workspace_id,
                thread_id,
                attachment_rel_path,
                thumbnail,
                request_rel_path,
                expected_sha256,
                expected_byte_len,
            } => {
                self.dispatch_load_remote_thread_attachment_bytes(
                    &host_id,
                    &shared_workspace_id,
                    &thread_id,
                    attachment_rel_path,
                    thumbnail,
                    request_rel_path,
                    expected_sha256,
                    expected_byte_len,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteTranscriptPage {
                host_id,
                thread_id,
                shared_workspace_id,
                before_seq,
                after_seq,
                limit,
            } => {
                self.dispatch_load_remote_transcript_page(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    before_seq,
                    after_seq,
                    limit,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteWorkspaceDir {
                host_id,
                shared_workspace_id,
                relative_path,
                source,
            } => {
                self.dispatch_load_remote_workspace_dir(
                    &host_id,
                    &shared_workspace_id,
                    relative_path,
                    source,
                );
                Ok(None)
            }
            UiCommand::ReadRemoteWorkspaceFile {
                host_id,
                shared_workspace_id,
                relative_path,
            } => {
                self.dispatch_read_remote_workspace_file(
                    &host_id,
                    &shared_workspace_id,
                    &relative_path,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteThreadChanges {
                host_id,
                thread_id,
                shared_workspace_id,
            } => {
                self.dispatch_load_remote_thread_changes(&host_id, &thread_id, shared_workspace_id);
                Ok(None)
            }
            UiCommand::CloseRemoteThread => {
                self.close_active_remote_thread_view();
                Ok(None)
            }
            UiCommand::SendRemoteThreadPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                steer,
                draft_key,
                draft_version,
                submission_id,
            } => {
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    steer,
                    draft_key,
                    draft_version,
                    submission_id,
                );
                Ok(None)
            }
            UiCommand::SendRemoteAnnotatedPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                annotations,
                steer,
                draft_key,
                draft_version,
                submission_id,
            } => {
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    annotations,
                    Vec::new(),
                    Vec::new(),
                    steer,
                    draft_key,
                    draft_version,
                    submission_id,
                );
                Ok(None)
            }
            UiCommand::SendRemoteMediaPrompt {
                host_id,
                thread_id,
                shared_workspace_id,
                content,
                references,
                annotations,
                images,
                files,
                steer,
                draft_key,
                draft_version,
                submission_id,
            } => {
                self.dispatch_send_remote_thread_prompt(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    content,
                    references,
                    annotations,
                    images,
                    files,
                    steer,
                    draft_key,
                    draft_version,
                    submission_id,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteContextProposals {
                host_id,
                thread_id,
                shared_workspace_id,
                view_generation,
                request_seq,
            } => {
                self.dispatch_load_remote_context_proposals(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    view_generation,
                    request_seq,
                );
                Ok(None)
            }
            UiCommand::ResolveRemoteContextProposal {
                operation_id,
                host_id,
                thread_id,
                shared_workspace_id,
                proposal_id,
                decision,
                view_generation,
                request_seq,
            } => {
                self.dispatch_resolve_remote_context_proposal(
                    operation_id,
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    &proposal_id,
                    decision,
                    view_generation,
                    request_seq,
                );
                Ok(None)
            }
            UiCommand::LoadRemotePinnedOutputs {
                host_id,
                thread_id,
                shared_workspace_id,
                view_generation,
                request_seq,
            } => {
                self.dispatch_load_remote_pinned_outputs(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    view_generation,
                    request_seq,
                );
                Ok(None)
            }
            UiCommand::SetRemotePinnedOutput {
                operation_id,
                host_id,
                thread_id,
                shared_workspace_id,
                action,
                view_generation,
                request_seq,
            } => {
                self.dispatch_set_remote_pinned_output(
                    operation_id,
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    action,
                    view_generation,
                    request_seq,
                );
                Ok(None)
            }
            UiCommand::ResolveRemoteInteraction {
                host_id,
                thread_id,
                shared_workspace_id,
                interaction_id,
                action,
            } => {
                self.dispatch_resolve_remote_interaction(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    &interaction_id,
                    action,
                );
                Ok(None)
            }
            UiCommand::ReconcileRemoteDelegations { host_id } => {
                self.dispatch_reconcile_remote_delegations(&host_id, now);
                Ok(None)
            }
            UiCommand::RemoteRenameThread {
                host_id,
                thread_id,
                shared_workspace_id,
                title,
            } => {
                self.dispatch_remote_rename_thread(&host_id, &thread_id, shared_workspace_id, title);
                Ok(None)
            }
            UiCommand::RemoteArchiveThread {
                host_id,
                thread_id,
                shared_workspace_id,
            } => {
                self.dispatch_remote_archive_thread(&host_id, &thread_id, shared_workspace_id);
                Ok(None)
            }
            UiCommand::RemoteUnarchiveThread {
                host_id,
                thread_id,
                shared_workspace_id,
                include_descendants,
            } => {
                self.dispatch_remote_unarchive_thread(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    include_descendants,
                );
                Ok(None)
            }
            UiCommand::RemoteSetThreadPinned {
                host_id,
                thread_id,
                shared_workspace_id,
                pinned,
            } => {
                self.dispatch_remote_set_thread_pinned(
                    &host_id,
                    &thread_id,
                    shared_workspace_id,
                    pinned,
                );
                Ok(None)
            }
            UiCommand::RemoteForkThread {
                host_id,
                source_thread_id,
                shared_workspace_id,
                fork_from_item_seq,
                fork_from_item_id,
            } => {
                self.dispatch_remote_fork_thread(
                    &host_id,
                    &source_thread_id,
                    shared_workspace_id,
                    fork_from_item_seq,
                    fork_from_item_id,
                );
                Ok(None)
            }
            UiCommand::LoadRemoteScheduledTasks {
                host_id,
                shared_workspace_id,
            } => {
                self.dispatch_load_remote_scheduled_tasks(&host_id, shared_workspace_id);
                Ok(None)
            }
            UiCommand::RemoteRunScheduledTask {
                host_id,
                task_id,
                shared_workspace_id,
            } => {
                self.dispatch_remote_run_scheduled_task(&host_id, &task_id, shared_workspace_id);
                Ok(None)
            }
            UiCommand::RemoteToggleScheduledTask {
                host_id,
                task_id,
                shared_workspace_id,
                enabled,
            } => {
                self.dispatch_remote_toggle_scheduled_task(
                    &host_id,
                    &task_id,
                    shared_workspace_id,
                    enabled,
                );
                Ok(None)
            }
            UiCommand::ForkThread {
                source_thread_id,
                fork_from_item_seq,
                fork_from_item_id,
                remote_host_id,
            } => self.handle_fork_thread(
                source_thread_id,
                fork_from_item_seq,
                fork_from_item_id,
                remote_host_id,
                now,
            ),
            UiCommand::RenameThread { thread_id, title } => {
                match self.db.rename_thread(&thread_id, &title, now) {
                    Ok(Some(final_title)) => {
                        if let Ok(Some(meta)) = self.db.get_thread_metadata(&thread_id, now)
                            && meta.harness == HarnessKind::Codex
                        {
                            let _ = self.best_effort_codex_rename_thread(
                                &thread_id,
                                meta.native_session_id.as_deref(),
                                &final_title,
                            );
                        }
                        Ok(Some(CoreEvent::ThreadTitleUpdated {
                            thread_id,
                            title: final_title,
                        }))
                    }
                    Ok(None) => Err(format!("thread '{thread_id}' not found")),
                    Err(e) => Err(e.to_string()),
                }
            }
            UiCommand::CountThreadDescendants { thread_id } => self
                .db
                .count_active_descendant_threads(&thread_id)
                .map(|active_descendant_count| {
                    Some(CoreEvent::ThreadDescendantCount {
                        thread_id,
                        active_descendant_count,
                    })
                })
                .map_err(|e| e.to_string()),
            UiCommand::ArchiveThread { thread_id } => {
                self.execute_archive_thread_cascade(&thread_id, now).map(Some)
            }
            UiCommand::UnarchiveThread {
                thread_id,
                include_descendants,
            } => self
                .execute_unarchive_thread(&thread_id, include_descendants, now)
                .map(Some),
            UiCommand::ListArchivedThreads => self
                .db
                .list_archived_threads(now)
                .map(|list| Some(CoreEvent::ArchivedThreadsLoaded(list)))
                .map_err(|e| e.to_string()),
            UiCommand::PurgeAllArchivedThreads => self
                .db
                .purge_archived_thread_ids()
                .and_then(|deleted| {
                    for tid in &deleted {
                        self.retire_thread_caches(tid, true);
                        // WO-B: Permanently deleted parent must never wake; deleted target notifies
                        // any still-active listener with Interrupted.
                        self.mark_watches_undeliverable_for_unavailable_parent(
                            tid,
                            "被通知父会话已被永久删除，无法投递 Watch 唤醒",
                            now,
                        );
                        self.settle_target_watches_unconditionally(
                            tid,
                            WatchTerminalOutcome::Interrupted,
                            Some("目标会话已被永久删除"),
                            now,
                        );
                    }
                    let archived_threads = self.db.list_archived_threads(now)?;
                    Ok(Some(CoreEvent::ArchivedThreadsPurged {
                        deleted_count: deleted.len(),
                        deleted_thread_ids: deleted,
                        archived_threads,
                    }))
                })
                .map_err(|e| e.to_string()),
            UiCommand::ScanLocalSessions { roots } => {
                match self.db.list_imported_native_session_map() {
                    Ok(existing_map) => {
                        self.local_session_workers.retain(|h| !h.is_finished());
                        let result_tx = self.async_result_tx.clone();
                        let cancel = self.local_session_cancel.clone();
                        let spawn_res = thread::Builder::new()
                            .name("local-session-scan".to_string())
                            .spawn(move || {
                                if cancel.load(Ordering::Acquire) {
                                    return;
                                }
                                let summary = crate::harness::local_sessions::scan_local_sessions(
                                    roots.as_ref(),
                                    &existing_map,
                                    now,
                                );
                                let _ = send_async_result_cancellable(
                                    &result_tx,
                                    &cancel,
                                    WorkerAsyncResult::LocalSessionsScanned(summary),
                                );
                            });
                        match spawn_res {
                            Ok(handle) => {
                                self.local_session_workers.push(handle);
                                Ok(None)
                            }
                            Err(err) => Err(format!("启动本地会话扫描线程失败：{err}")),
                        }
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            UiCommand::ImportLocalSessions { items, roots } => {
                if items.is_empty() {
                    let mut outcome = crate::model::LocalSessionImportOutcome::default();
                    outcome.workspaces = self.db.list_projects(now).unwrap_or_default();
                    return self.emit(CoreEvent::LocalSessionsImported(outcome));
                }
                let existing_map = match self.db.list_imported_native_session_map() {
                    Ok(m) => m,
                    Err(e) => {
                        return self.emit(CoreEvent::Error {
                            operation: op.to_string(),
                            message: e.to_string(),
                        });
                    }
                };
                let mut known_receipts_by_key: HashMap<(&'static str, String), HashSet<String>> =
                    HashMap::new();
                for item in &items {
                    let ext_id = item.external_session_id.trim();
                    if !ext_id.is_empty()
                        && let Ok(Some(local_tid)) = self
                            .db
                            .find_thread_id_by_harness_and_native_session(item.harness, ext_id)
                        && let Ok(receipts) = self.db.list_known_receipt_ids_for_thread(&local_tid)
                        && !receipts.is_empty()
                    {
                        known_receipts_by_key
                            .insert((item.harness.code(), ext_id.to_string()), receipts);
                    }
                }
                self.local_session_workers.retain(|h| !h.is_finished());
                self.next_local_import_batch_id = self.next_local_import_batch_id.saturating_add(1);
                let batch_id = self.next_local_import_batch_id;
                let total_items = items.len();
                let result_tx = self.async_result_tx.clone();
                let cancel = self.local_session_cancel.clone();
                let spawn_res = thread::Builder::new()
                    .name("local-session-import-parse".to_string())
                    .spawn(move || {
                        for item in items {
                            if cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let key = (item.harness, item.external_session_id.trim().to_string());
                            let item_result =
                                if !key.1.is_empty() && existing_map.contains_key(&key) {
                                    LocalSessionPreparedItem::Duplicate
                                } else {
                                    let known = known_receipts_by_key
                                        .get(&(item.harness.code(), key.1.clone()));
                                    match crate::harness::local_sessions::load_local_session_transcript_with_known_receipts(
                                        &item,
                                        roots.as_ref(),
                                        known,
                                    ) {
                                        Ok(transcript_items) => {
                                            LocalSessionPreparedItem::Ready(item, transcript_items)
                                        }
                                        Err(err) => LocalSessionPreparedItem::Failed(format!(
                                            "{} ({}): 读取/校验历史失败: {err}",
                                            item.title, item.external_session_id
                                        )),
                                    }
                                };
                            if !send_async_result_cancellable(
                                &result_tx,
                                &cancel,
                                WorkerAsyncResult::LocalSessionImportItemReady {
                                    batch_id,
                                    item_result,
                                },
                            ) {
                                break;
                            }
                        }
                    });
                match spawn_res {
                    Ok(handle) => {
                        self.active_local_imports.insert(
                            batch_id,
                            LocalImportBatchState {
                                remaining: total_items,
                                outcome: crate::model::LocalSessionImportOutcome::default(),
                            },
                        );
                        self.local_session_workers.push(handle);
                        Ok(None)
                    }
                    Err(err) => Err(format!("启动本地会话导入解析线程失败：{err}")),
                }
            }
            UiCommand::RefreshAgyQuota { force } => {
                self.trigger_agy_quota_refresh(force);
                Ok(None)
            }
            UiCommand::SaveQuotaBackcalcSamples { samples } => {
                self.handle_save_quota_backcalc_samples(samples, now);
                Ok(None)
            }
            UiCommand::SetWatchdogConfig { config } => {
                self.set_watchdog_config(config);
                Ok(None)
            }
            UiCommand::DismissWatchdogAlert { thread_id } => {
                self.dismiss_watchdog_alert(&thread_id);
                Ok(None)
            }
            UiCommand::AskBtwSideExplain {
                request_id,
                thread_id,
                workspace_path,
                harness,
                model_id,
                prompt,
            } => {
                self.handle_ask_btw_side_explain(
                    request_id,
                    thread_id,
                    workspace_path,
                    harness,
                    model_id,
                    prompt,
                );
                Ok(None)
            }
            UiCommand::CancelBtwSideExplain { request_id } => {
                self.handle_cancel_btw_side_explain(request_id);
                Ok(None)
            }
            UiCommand::RequestComposerPrediction {
                thread_id,
                harness,
                model_id,
            } => {
                self.handle_request_composer_prediction(thread_id, harness, model_id, now);
                Ok(None)
            }
            UiCommand::CancelComposerPrediction { thread_id } => {
                self.handle_cancel_composer_prediction(thread_id);
                Ok(None)
            }
            UiCommand::ConfigureMcpBridge {
                enabled,
                port,
                allow_user_turn_trigger,
            } => {
                self.handle_configure_mcp_bridge(enabled, port, allow_user_turn_trigger, now);
                Ok(None)
            }
            UiCommand::RotateMcpBridgeToken => {
                self.handle_rotate_mcp_bridge_token(now);
                Ok(None)
            }
            UiCommand::RemoveMcpBridgeSubscription { subscription_id } => {
                self.handle_remove_mcp_bridge_subscription(&subscription_id, now);
                Ok(None)
            }
            UiCommand::UpsertScheduledTask { draft } => {
                self.handle_upsert_scheduled_task(draft, false, now)
                    .map(|_| None)
            }
            UiCommand::UpsertScheduledTaskWithOptions {
                draft,
                run_immediately,
            } => self
                .handle_upsert_scheduled_task(draft, run_immediately, now)
                .map(|_| None),
            UiCommand::SetScheduledTaskEnabled { task_id, enabled } => {
                self.handle_set_scheduled_task_enabled(&task_id, enabled, now)
                    .map(|_| None)
            }
            UiCommand::DeleteScheduledTask { task_id } => {
                self.handle_delete_scheduled_task(&task_id, now)
                    .map(|_| None)
            }
            UiCommand::RunScheduledTaskNow { task_id } => {
                self.trigger_scheduled_task(&task_id, "manual", None, true, now)
                    .map(|_| None)
            }
            UiCommand::LoadScheduledTaskRuns { task_id, limit } => {
                self.handle_load_scheduled_task_runs(&task_id, limit);
                Ok(None)
            }
            UiCommand::SyncScheduledTasksWithOs => {
                self.sync_scheduled_tasks_with_os(now);
                Ok(None)
            }
            UiCommand::LoadGlobalDelegationRoutes => self
                .db
                .get_global_delegation_routes()
                .map(|routes| Some(CoreEvent::GlobalDelegationRoutesUpdated(routes)))
                .map_err(|e| e.to_string()),
            UiCommand::SaveGlobalDelegationRoutes { routes } => self
                .db
                .set_global_delegation_routes(&routes, now)
                .map(|()| Some(CoreEvent::GlobalDelegationRoutesUpdated(routes)))
                .map_err(|e| e.to_string()),
            UiCommand::LoadProjectContext { project_id } => {
                self.build_project_context_event(&project_id, now).map(Some)
            }
            UiCommand::SaveProjectContextProfile {
                project_id,
                conventions_text,
                delegation_override,
            } => (|| -> Result<Option<CoreEvent>, String> {
                // WO-160 (P1-3): Step 0 BEFORE SQLite commit — invalidate active Pi sidecars
                // under `project_id` so concurrent compaction cannot project stale conventions.
                let affected_pi = self.invalidate_pi_sidecars_for_project_step0(&project_id, now);
                self.db
                    .upsert_project_conventions(&project_id, &conventions_text, now)
                    .map_err(|e| e.to_string())?;
                self.db
                    .set_project_delegation_override(&project_id, &delegation_override, now)
                    .map_err(|e| e.to_string())?;
                self.refresh_live_pi_sidecars_after_tx(&affected_pi, &project_id, now);
                self.build_project_context_event(&project_id, now).map(Some)
            })(),
            UiCommand::UpsertProjectCredentialGuide {
                project_id,
                alias,
                purpose,
                allowed_actions,
                usage_hint,
                require_approval,
            } => (|| -> Result<Option<CoreEvent>, String> {
                let affected_pi = self.invalidate_pi_sidecars_for_project_step0(&project_id, now);
                self.db
                    .upsert_project_credential_guide(
                        &project_id,
                        &alias,
                        &purpose,
                        &allowed_actions,
                        &usage_hint,
                        require_approval,
                        now,
                    )
                    .map_err(|e| e.to_string())?;
                self.refresh_live_pi_sidecars_after_tx(&affected_pi, &project_id, now);
                self.build_project_context_event(&project_id, now).map(Some)
            })(),
            UiCommand::RevokeProjectCredentialGuide {
                guide_id,
                project_id,
            } => (|| -> Result<Option<CoreEvent>, String> {
                let affected_pi = self.invalidate_pi_sidecars_for_project_step0(&project_id, now);
                self.db
                    .revoke_project_credential_guide(&guide_id, now)
                    .map_err(|e| e.to_string())?;
                self.refresh_live_pi_sidecars_after_tx(&affected_pi, &project_id, now);
                self.build_project_context_event(&project_id, now).map(Some)
            })(),
            UiCommand::LoadThreadContextInspector { thread_id } => self
                .build_thread_context_inspector_snapshot(&thread_id, now)
                .map(|snap| Some(CoreEvent::ThreadContextInspectorLoaded(snap))),
            UiCommand::AddPinnedFact {
                scope_kind,
                thread_id,
                project_id,
                fact_kind,
                content,
                source_item_id,
                source_item_seq,
            } => (|| -> Result<Option<CoreEvent>, String> {
                let (step0_pi_tids, step0_pid): (Vec<String>, Option<String>) = match scope_kind {
                    crate::context::FactScopeKind::Thread => {
                        if let Some(tid) = thread_id.as_deref()
                            && let Ok(Some(meta)) = self.db.get_thread_metadata(tid, now)
                            && meta.harness == HarnessKind::Pi
                        {
                            self.invalidate_active_pi_sidecar_step0(tid, &meta.workspace_id, now);
                            (vec![tid.to_string()], Some(meta.workspace_id))
                        } else {
                            (Vec::new(), None)
                        }
                    }
                    crate::context::FactScopeKind::Project => {
                        if let Some(pid) = project_id.as_deref() {
                            (
                                self.invalidate_pi_sidecars_for_project_step0(pid, now),
                                Some(pid.to_string()),
                            )
                        } else {
                            (Vec::new(), None)
                        }
                    }
                };
                self.db
                    .add_pinned_fact(
                        scope_kind,
                        thread_id.as_deref(),
                        project_id.as_deref(),
                        fact_kind,
                        &content,
                        source_item_id.as_deref(),
                        source_item_seq,
                        now,
                    )
                    .map_err(|e| e.to_string())?;
                if let Some(ref pid) = step0_pid {
                    self.refresh_live_pi_sidecars_after_tx(&step0_pi_tids, pid, now);
                }
                if let Some(tid) = thread_id.as_deref() {
                    self.build_thread_context_inspector_snapshot(tid, now)
                        .map(|snap| Some(CoreEvent::ThreadContextInspectorLoaded(snap)))
                } else if let Some(pid) = project_id.as_deref() {
                    for (tid, _, _) in self
                        .db
                        .list_threads_for_workspace(pid)
                        .unwrap_or_default()
                    {
                        if let Ok(snap) = self.build_thread_context_inspector_snapshot(&tid, now) {
                            self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                        }
                    }
                    self.build_project_context_event(pid, now).map(Some)
                } else {
                    Ok(None)
                }
            })(),
            UiCommand::RevokePinnedFact {
                fact_id,
                thread_id,
                project_id,
            } => (|| -> Result<Option<CoreEvent>, String> {
                // WO-160 (R3-P1-02 / P1-3): Step 0 BEFORE SQLite commit — inspect the fact's scope
                // and atomically invalidate affected active Pi sidecars on disk first so zero-IPC
                // extension can NEVER project a revoked fact during or after the revocation window!
                let existing_fact = self.db.get_pinned_fact(&fact_id).ok().flatten();
                let (step0_pi_tids, step0_pid): (Vec<String>, Option<String>) =
                    if let Some(ref existing) = existing_fact {
                        match existing.scope_kind {
                            crate::context::FactScopeKind::Thread => {
                                if let Some(tid) = existing.thread_id.as_deref()
                                    && let Ok(Some(meta)) = self.db.get_thread_metadata(tid, now)
                                    && meta.harness == HarnessKind::Pi
                                {
                                    self.invalidate_active_pi_sidecar_step0(
                                        tid,
                                        &meta.workspace_id,
                                        now,
                                    );
                                    (vec![tid.to_string()], Some(meta.workspace_id))
                                } else {
                                    (Vec::new(), None)
                                }
                            }
                            crate::context::FactScopeKind::Project => {
                                if let Some(pid) = existing.project_id.as_deref() {
                                    (
                                        self.invalidate_pi_sidecars_for_project_step0(pid, now),
                                        Some(pid.to_string()),
                                    )
                                } else {
                                    (Vec::new(), None)
                                }
                            }
                        }
                    } else if let Some(tid) = thread_id.as_deref()
                        && let Ok(Some(meta)) = self.db.get_thread_metadata(tid, now)
                        && meta.harness == HarnessKind::Pi
                    {
                        self.invalidate_active_pi_sidecar_step0(tid, &meta.workspace_id, now);
                        (vec![tid.to_string()], Some(meta.workspace_id))
                    } else if let Some(pid) = project_id.as_deref() {
                        (
                            self.invalidate_pi_sidecars_for_project_step0(pid, now),
                            Some(pid.to_string()),
                        )
                    } else {
                        (Vec::new(), None)
                    };
                let revoked = self
                    .db
                    .revoke_pinned_fact(&fact_id, now)
                    .map_err(|e| e.to_string())?;
                if let Some(ref pid) = step0_pid {
                    self.refresh_live_pi_sidecars_after_tx(&step0_pi_tids, pid, now);
                }
                if let Some(tid) = thread_id.as_deref().or(revoked.thread_id.as_deref()) {
                    self.build_thread_context_inspector_snapshot(tid, now)
                        .map(|snap| Some(CoreEvent::ThreadContextInspectorLoaded(snap)))
                } else if let Some(pid) = project_id.as_deref().or(revoked.project_id.as_deref()) {
                    for (tid, _, _) in self
                        .db
                        .list_threads_for_workspace(pid)
                        .unwrap_or_default()
                    {
                        if let Ok(snap) = self.build_thread_context_inspector_snapshot(&tid, now) {
                            self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                        }
                    }
                    self.build_project_context_event(pid, now).map(Some)
                } else {
                    Ok(None)
                }
            })(),
            UiCommand::ResolveContextProposal {
                operation_id,
                thread_id,
                proposal_id,
                expected_proposal_seq,
                expected_target,
                decision,
            } => (|| -> Result<Option<CoreEvent>, String> {
                match self.execute_resolve_context_proposal(
                    &thread_id,
                    proposal_id,
                    expected_proposal_seq,
                    expected_target,
                    decision,
                    now,
                ) {
                    Ok(mut_res) => Ok(Some(CoreEvent::ContextMutationResult {
                        operation_id,
                        thread_id: Some(thread_id),
                        project_id: Some(mut_res.project_id),
                        ok: true,
                        error_code: None,
                        message: None,
                    })),
                    Err(err) => {
                        let meta = self.db.get_thread_metadata(&thread_id, now).ok().flatten();
                        let msg = err.to_string();
                        if let Ok(snap) =
                            self.build_thread_context_inspector_snapshot(&thread_id, now)
                        {
                            self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                        }
                        self.emit(CoreEvent::ContextMutationResult {
                            operation_id,
                            thread_id: Some(thread_id),
                            project_id: meta.map(|m| m.workspace_id),
                            ok: false,
                            error_code: Some(err.error_code().to_string()),
                            message: Some(msg),
                        });
                        Ok(None)
                    }
                }
            })(),
            UiCommand::UpdatePinnedFact {
                operation_id,
                fact_id,
                expected_revision,
                topic_key,
                fact_kind,
                content,
            } => (|| -> Result<Option<CoreEvent>, String> {
                let existing_fact = self.db.get_pinned_fact(&fact_id).ok().flatten();
                let (step0_pi_tids, step0_pid): (Vec<String>, Option<String>) =
                    if let Some(ref existing) = existing_fact {
                        match existing.scope_kind {
                            crate::context::FactScopeKind::Thread => {
                                if let Some(tid) = existing.thread_id.as_deref()
                                    && let Ok(Some(meta)) = self.db.get_thread_metadata(tid, now)
                                    && meta.harness == HarnessKind::Pi
                                {
                                    self.invalidate_active_pi_sidecar_step0(
                                        tid,
                                        &meta.workspace_id,
                                        now,
                                    );
                                    (vec![tid.to_string()], Some(meta.workspace_id))
                                } else {
                                    (Vec::new(), None)
                                }
                            }
                            crate::context::FactScopeKind::Project => {
                                if let Some(pid) = existing.project_id.as_deref() {
                                    (
                                        self.invalidate_pi_sidecars_for_project_step0(pid, now),
                                        Some(pid.to_string()),
                                    )
                                } else {
                                    (Vec::new(), None)
                                }
                            }
                        }
                    } else {
                        (Vec::new(), None)
                    };
                match self.db.update_pinned_fact_checked(
                    &fact_id,
                    expected_revision,
                    topic_key.as_deref(),
                    fact_kind,
                    &content,
                    now,
                ) {
                    Ok(mut_res) => {
                        if let Some(ref pid) = step0_pid {
                            self.refresh_live_pi_sidecars_after_tx(&step0_pi_tids, pid, now);
                        }
                        let mut emitted_tids: std::collections::HashSet<String> =
                            std::collections::HashSet::new();
                        for tid in &mut_res.affected_thread_ids {
                            if emitted_tids.insert(tid.clone())
                                && let Ok(snap) =
                                    self.build_thread_context_inspector_snapshot(tid, now)
                            {
                                self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                            }
                        }
                        if existing_fact
                            .as_ref()
                            .is_some_and(|f| f.scope_kind == crate::context::FactScopeKind::Project)
                        {
                            for (tid, _, _) in self
                                .db
                                .list_threads_for_workspace(&mut_res.project_id)
                                .unwrap_or_default()
                            {
                                if emitted_tids.insert(tid.clone())
                                    && let Ok(snap) =
                                        self.build_thread_context_inspector_snapshot(&tid, now)
                                {
                                    self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                                }
                            }
                            if let Ok(ev) =
                                self.build_project_context_event(&mut_res.project_id, now)
                            {
                                self.emit(ev);
                            }
                        }
                        Ok(Some(CoreEvent::ContextMutationResult {
                            operation_id,
                            thread_id: existing_fact.as_ref().and_then(|f| f.thread_id.clone()),
                            project_id: Some(mut_res.project_id),
                            ok: true,
                            error_code: None,
                            message: None,
                        }))
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if let Some(tid) = existing_fact.as_ref().and_then(|f| f.thread_id.as_deref())
                            && let Ok(snap) = self.build_thread_context_inspector_snapshot(tid, now)
                        {
                            self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                        }
                        self.emit(CoreEvent::ContextMutationResult {
                            operation_id,
                            thread_id: existing_fact.as_ref().and_then(|f| f.thread_id.clone()),
                            project_id: existing_fact.as_ref().and_then(|f| f.project_id.clone()),
                            ok: false,
                            error_code: Some(err.error_code().to_string()),
                            message: Some(msg),
                        });
                        Ok(None)
                    }
                }
            })(),
            UiCommand::UpdateProjectCredentialGuide {
                operation_id,
                guide_id,
                expected_revision,
                alias,
                purpose,
                allowed_actions,
                usage_hint,
                require_approval,
            } => (|| -> Result<Option<CoreEvent>, String> {
                let existing_pid: Option<String> = self
                    .db
                    .conn()
                    .query_row(
                        "SELECT project_id FROM project_credential_guides WHERE guide_id = ?1",
                        rusqlite::params![&guide_id],
                        |row| row.get(0),
                    )
                    .ok();
                let step0_pi_tids = existing_pid
                    .as_deref()
                    .map(|pid| self.invalidate_pi_sidecars_for_project_step0(pid, now))
                    .unwrap_or_default();
                match self.db.update_project_credential_guide_checked(
                    &guide_id,
                    expected_revision,
                    &alias,
                    &purpose,
                    &allowed_actions,
                    &usage_hint,
                    require_approval,
                    now,
                ) {
                    Ok(mut_res) => {
                        self.refresh_live_pi_sidecars_after_tx(
                            &step0_pi_tids,
                            &mut_res.project_id,
                            now,
                        );
                        for tid in &mut_res.affected_thread_ids {
                            if let Ok(snap) = self.build_thread_context_inspector_snapshot(tid, now) {
                                self.emit(CoreEvent::ThreadContextInspectorLoaded(snap));
                            }
                        }
                        if let Ok(ev) = self.build_project_context_event(&mut_res.project_id, now) {
                            self.emit(ev);
                        }
                        Ok(Some(CoreEvent::ContextMutationResult {
                            operation_id,
                            thread_id: None,
                            project_id: Some(mut_res.project_id),
                            ok: true,
                            error_code: None,
                            message: None,
                        }))
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        if let Some(ref pid) = existing_pid
                            && let Ok(ev) = self.build_project_context_event(pid, now)
                        {
                            self.emit(ev);
                        }
                        self.emit(CoreEvent::ContextMutationResult {
                            operation_id,
                            thread_id: None,
                            project_id: existing_pid,
                            ok: false,
                            error_code: Some(err.error_code().to_string()),
                            message: Some(msg),
                        });
                        Ok(None)
                    }
                }
            })(),
            UiCommand::SubmitPrompt { .. }
            | UiCommand::SubmitAnnotatedPrompt { .. }
            | UiCommand::SubmitMediaPrompt { .. }
            | UiCommand::StopTurn { .. }
            | UiCommand::ResolveApproval { .. }
            | UiCommand::ResolveApprovalForSession { .. }
            | UiCommand::ResolveQuestion { .. }
            | UiCommand::ResolveMultiQuestion { .. }
            | UiCommand::CancelQuestion { .. }
            | UiCommand::MarkChangesRead { .. }
            | UiCommand::RefreshModels { .. }
            | UiCommand::SampleMemoryTelemetry
            | UiCommand::ReclaimIdleProcess { .. }
            | UiCommand::PreparePiSession { .. }
            | UiCommand::SetAgySessionMode { .. }
            | UiCommand::SetThreadPermissionMode { .. }
            | UiCommand::StageNewCodexThreadPermission { .. }
            | UiCommand::StageNewAgyThreadPermission { .. }
            | UiCommand::EditAndRerunAgyMessage { .. }
            | UiCommand::CheckDisconnectRecovery { .. }
            | UiCommand::ConfirmDisconnectRetry { .. }
            | UiCommand::DismissDisconnectRetry { .. }
            | UiCommand::Shutdown => Ok(None),
        };

        match result {
            Ok(Some(event)) => self.emit(event),
            Ok(None) => {}
            Err(message) => self.emit(CoreEvent::Error {
                operation: op.to_string(),
                message,
            }),
        }
    }

    /// Executes full local cascade archive (settling interactions, watches, delegations, native
    /// harness archive, and retiring runtime caches) shared identically by `UiCommand::ArchiveThread`
    /// and Peer RPC `archive_thread` (`WO-007` / `WO-181`).
    pub(super) fn execute_archive_thread_cascade(
        &mut self,
        thread_id: &str,
        now: i64,
    ) -> Result<CoreEvent, String> {
        if self
            .db
            .get_thread_metadata(thread_id, now)
            .ok()
            .flatten()
            .is_some()
        {
            let mut pre_ids = vec![thread_id.to_string()];
            if let Ok(desc) = self.db.collect_descendant_thread_ids(thread_id) {
                pre_ids.extend(desc);
            }
            for tid in &pre_ids {
                let _ = self.settle_thread_pending_interactions(
                    tid,
                    "会话已归档，待确认项已自动结清",
                    now,
                );
            }
        }
        match self.db.archive_thread_cascade(thread_id, now) {
            Ok(subtree_metas) => {
                let archived_thread_ids: Vec<String> =
                    subtree_metas.iter().map(|m| m.id.clone()).collect();
                let mut native_archive_synced_count = 0usize;
                for meta in &subtree_metas {
                    self.thread_mailbox.remove_thread(&meta.id);
                    self.long_session_states.remove(&meta.id);
                    if self.long_session_enabled_threads.remove(&meta.id) {
                        let _ = self.db.set_thread_long_session_enabled(&meta.id, false, now);
                    }
                    self.record_delegation_terminal_for_child(
                        &meta.id,
                        DelegationPhase::Cancelled,
                        Some("会话已归档"),
                        now,
                    );
                    self.mark_watches_undeliverable_for_unavailable_parent(
                        &meta.id,
                        "被通知父会话已归档，未触发新回合",
                        now,
                    );
                    self.in_flight_timer_wakes.remove(&meta.id);
                    self.last_posted_timer_wake_digests.remove(&meta.id);
                    self.ui_queued_message_counts.remove(&meta.id);
                    self.emit(CoreEvent::ThreadTimersUpdated {
                        thread_id: meta.id.clone(),
                        timers: Vec::new(),
                    });
                    let synced = match meta.harness {
                        HarnessKind::Codex => self.best_effort_codex_archive_thread(
                            &meta.id,
                            meta.native_session_id.as_deref(),
                            now,
                        ),
                        HarnessKind::Agy
                        | HarnessKind::OpenCode
                        | HarnessKind::QwenCode
                        | HarnessKind::Kilo
                        | HarnessKind::Omp
                        | HarnessKind::Cline => {
                            self.best_effort_agy_archive_thread(&meta.id, now)
                        }
                        HarnessKind::Pi => self.best_effort_pi_archive_thread(&meta.id, now),
                    };
                    self.retire_thread_caches(&meta.id, false);
                    self.settle_target_watches_unconditionally(
                        &meta.id,
                        WatchTerminalOutcome::Cancelled,
                        Some("目标会话已归档"),
                        now,
                    );
                    if synced {
                        native_archive_synced_count += 1;
                    }
                }
                let archived_threads = self.db.list_archived_threads(now).unwrap_or_default();
                Ok(CoreEvent::ThreadArchived {
                    root_thread_id: thread_id.to_string(),
                    archived_thread_ids,
                    archived_threads,
                    native_archive_synced_count,
                })
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Executes full local cascade unarchive shared identically by `UiCommand::UnarchiveThread`
    /// and Peer RPC `unarchive_thread` (`WO-007` / `WO-181`).
    pub(super) fn execute_unarchive_thread(
        &mut self,
        thread_id: &str,
        include_descendants: bool,
        now: i64,
    ) -> Result<CoreEvent, String> {
        match self
            .db
            .unarchive_thread(thread_id, include_descendants, now)
        {
            Ok(restored_threads) => {
                for meta in &restored_threads {
                    if meta.harness == HarnessKind::Codex {
                        let _ = self.best_effort_codex_unarchive_thread(
                            &meta.id,
                            meta.native_session_id.as_deref(),
                        );
                    }
                }
                let archived_threads = self.db.list_archived_threads(now).unwrap_or_default();
                Ok(CoreEvent::ThreadUnarchived {
                    root_thread_id: thread_id.to_string(),
                    restored_threads,
                    archived_threads,
                })
            }
            Err(e) => Err(e.to_string()),
        }
    }

    pub(super) fn build_project_context_event(
        &self,
        project_id: &str,
        now: i64,
    ) -> Result<CoreEvent, String> {
        let profile = self
            .db
            .get_project_context_profile(project_id)
            .map_err(|e| e.to_string())?
            .unwrap_or_else(|| crate::store::ProjectContextProfileRecord {
                project_id: project_id.to_string(),
                conventions_text: String::new(),
                conventions_revision: 0,
                project_facts_revision: 0,
                guides_revision: 0,
                worktree_policy_revision: 0,
                delegation_override: crate::context::ProjectDelegationOverride::default(),
                updated_at_ms: now,
            });
        let credential_guides = self
            .db
            .list_project_credential_guides(project_id, false)
            .map_err(|e| e.to_string())?;
        let project_facts = self
            .db
            .list_pinned_facts_for_project(project_id, true)
            .map_err(|e| e.to_string())?;
        Ok(CoreEvent::ProjectContextLoaded {
            project_id: project_id.to_string(),
            profile,
            credential_guides,
            project_facts,
        })
    }

    pub(super) fn build_thread_context_inspector_snapshot(
        &self,
        thread_id: &str,
        now: i64,
    ) -> Result<ThreadContextInspectorSnapshot, String> {
        let meta = self
            .db
            .get_thread_metadata(thread_id, now)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("thread '{thread_id}' not found"))?;
        let ctx_state = self
            .db
            .get_thread_context_state(thread_id)
            .map_err(|e| e.to_string())?;
        let cap = self
            .db
            .get_thread_capability_profile(thread_id)
            .map_err(|e| e.to_string())?
            .unwrap_or(crate::context::CapabilityProfile::Standard);
        let eff = self
            .db
            .compute_effective_context_set_for_thread(thread_id, Vec::new())
            .map_err(|e| e.to_string())?;
        let rendered = crate::context::render_dynamic_context_block(
            &eff,
            crate::context::MAX_PINNED_FACTS_BYTES,
        );
        let active_facts_bytes = match rendered {
            crate::context::FactBlockRenderOutcome::Empty => 0,
            crate::context::FactBlockRenderOutcome::Rendered { byte_len, .. } => byte_len,
            crate::context::FactBlockRenderOutcome::Overflow { actual_bytes, .. } => actual_bytes,
        };
        let pending_proposals = self
            .db
            .list_pending_context_proposals_for_thread(thread_id)
            .map_err(|e| e.to_string())?;
        let mut scope_active_facts = self
            .db
            .list_pinned_facts_for_project(&meta.workspace_id, true)
            .map_err(|e| e.to_string())?;
        let thread_active_facts = self
            .db
            .list_pinned_facts_for_thread(thread_id, true)
            .map_err(|e| e.to_string())?;
        scope_active_facts.extend(thread_active_facts);
        let credential_guides = self
            .db
            .list_project_credential_guides(&meta.workspace_id, false)
            .map_err(|e| e.to_string())?;
        let approval_rule_enabled = self.is_long_session_enabled_for_thread(thread_id);
        let context_proposal_tool_ready = match meta.harness {
            HarnessKind::Pi
            | HarnessKind::Agy
            | HarnessKind::OpenCode
            | HarnessKind::QwenCode
            | HarnessKind::Kilo
            | HarnessKind::Omp
            | HarnessKind::Cline => true,
            HarnessKind::Codex => {
                let live_sid = meta
                    .native_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match live_sid {
                    None => true,
                    Some(sid) => ctx_state
                        .as_ref()
                        .and_then(|s| s.codex_context_tool_sid.as_deref())
                        .map(str::trim)
                        == Some(sid),
                }
            }
        };
        Ok(ThreadContextInspectorSnapshot {
            thread_id: thread_id.to_string(),
            workspace_id: meta.workspace_id,
            harness: meta.harness,
            capability_profile: cap,
            agy_billing_provenance: ctx_state
                .as_ref()
                .map(|s| s.agy_billing_provenance)
                .unwrap_or(crate::store::AgyBillingProvenance::DefaultAgentClean),
            compaction_generation: ctx_state.as_ref().map_or(0, |s| s.compaction_generation),
            delivery_status: ctx_state
                .as_ref()
                .map(|s| s.delivery_status)
                .unwrap_or(crate::store::ContextDeliveryStatus::Pending),
            frozen_prefix_hash: ctx_state
                .as_ref()
                .and_then(|s| s.frozen_prefix_hash.clone()),
            delivered_effective_digest: ctx_state
                .as_ref()
                .and_then(|s| s.delivered_effective_digest.clone()),
            active_facts: eff.active_facts,
            scope_active_facts,
            active_facts_bytes,
            max_facts_bytes: crate::context::MAX_PINNED_FACTS_BYTES,
            approval_rule_enabled,
            pending_proposals,
            credential_guides,
            context_proposal_tool_ready,
        })
    }

    pub(super) fn stop_thread_turn_with_reason(
        &mut self,
        thread_id: &str,
        cancel_reason: Option<&str>,
        now: i64,
    ) {
        let effective_reason = cancel_reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("目标会话已主动中止");
        self.thread_mailbox.pause_pending(thread_id);
        // WO-160 (P1-10): Active cancellation of a review thread (even before `CodexThreadPrepared`
        // completes!) MUST immediately finalize its pending verification as `unchecked`.
        let _ = self
            .db
            .finalize_pending_verification_unchecked_for_review_thread(
                thread_id,
                &format!("验收回合被主动取消（{effective_reason}），终裁 unchecked"),
                now,
            );
        self.record_delegation_terminal_for_child(
            thread_id,
            DelegationPhase::Cancelled,
            Some(effective_reason),
            now,
        );
        self.settle_scheduled_task_run_for_thread(
            thread_id,
            WatchTerminalOutcome::Cancelled,
            Some(effective_reason),
            now,
        );
        self.cancel_prediction(thread_id);
        // Persist the whole filtered stream before SQLite finalizes the first-delta row.
        if let Some(turn) = self.active_turns.get_mut(thread_id) {
            let mut prediction = std::mem::take(&mut turn.prediction);
            self.flush_codex_messages(thread_id, &mut prediction, now);
        }
        let active_turn = self.active_turns.remove(thread_id);
        let _cancelled_launch = self.pending_turn_launches.cancel(thread_id);
        if let Some(ref turn) = active_turn {
            if !turn.turn_id.trim().is_empty() {
                self.cancelled_codex_turns
                    .entry(thread_id.to_string())
                    .or_default()
                    .insert(turn.turn_id.clone());
            } else {
                *self
                    .codex_cancelled_unconfirmed_launches
                    .entry(thread_id.to_string())
                    .or_insert(0) += 1;
            }
        }
        let active_pi_turn = self.active_pi_turns.remove(thread_id);
        // R-014 Note 1: flush in-flight agy streamed thought/text to SQLite BEFORE
        // removing `active_agy_turns` so partial output before StopTurn is never lost.
        self.flush_agy_thought_block(thread_id, now);
        self.flush_agy_text_block(thread_id, now);
        let active_agy_turn = self.active_agy_turns.remove(thread_id);
        self.clear_pending_remote_acp_steer_replies(thread_id);
        self.advance_agy_wake_baseline(thread_id);
        if let Some(tracker) = self.agy_background_trackers.get_mut(thread_id) {
            tracker.clear_pending_idle_confirm();
        }
        self.agy_inflight_tools_by_wire_id.remove(thread_id);
        self.clear_child_turn_activity(thread_id);
        // R-010: drop any mid-reclaim buffered prompts belonging to the stopped thread.
        let removed_codex_queued = self
            .codex_lifecycle
            .remove_queued_prompts(|p| p.thread.id == thread_id)
            + self.shared.remove_deferred_codex_prompts(thread_id);
        if removed_codex_queued > 0 {
            let remaining = self.codex_lifecycle.queued_prompt_count();
            self.emit_reclaim_report(
                ReclaimPhase::Reclaiming,
                Vec::new(),
                if remaining == 0 {
                    "已取消回收暂存消息，继续等待旧进程归零…".to_string()
                } else {
                    format!(
                        "已取消当前会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                    )
                },
            );
        }
        let removed_pi_queued = self
            .pi_lifecycles
            .get_mut(thread_id)
            .map_or(0, |q| q.remove_queued_prompts(|p| p.thread.id == thread_id));
        if removed_pi_queued > 0 {
            let remaining = self.total_pi_queued_prompts();
            self.emit_pi_reclaim_report(
                Some(thread_id),
                ReclaimPhase::Reclaiming,
                Vec::new(),
                if remaining == 0 {
                    "已取消 Pi 回收暂存消息，继续等待旧进程归零…".to_string()
                } else {
                    format!(
                        "已取消当前 Pi 会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                    )
                },
                false,
            );
        }
        let removed_agy_queued = self
            .agy_lifecycles
            .get_mut(thread_id)
            .map_or(0, |q| q.remove_queued_prompts(|p| p.thread.id == thread_id));
        if removed_agy_queued > 0 {
            let remaining = self.total_agy_queued_prompts();
            self.emit_agy_reclaim_report(
                Some(thread_id),
                ReclaimPhase::Reclaiming,
                Vec::new(),
                if remaining == 0 {
                    "已取消 agy 回收暂存消息，继续等待旧进程归零…".to_string()
                } else {
                    format!(
                        "已取消当前 agy 会话暂存消息，回收队列仍余 {remaining} 条待发消息…"
                    )
                },
                false,
            );
        }
        let removed_queued = removed_codex_queued + removed_pi_queued + removed_agy_queued;
        self.on_long_session_compaction_finished(thread_id, false, now);
        let pending_ids: Vec<String> = self
            .pending_server_requests
            .iter()
            .filter(|(_, p)| p.local_thread_id == thread_id)
            .map(|(iid, _)| iid.clone())
            .collect();
        let fallback_role = self.codex_role_for_thread(thread_id);
        for interaction_id in &pending_ids {
            let req_role = self
                .context_runtime
                .pending_server_request_roles
                .remove(interaction_id)
                .unwrap_or(fallback_role);
            if let Some(pending) = self.pending_server_requests.remove(interaction_id)
                && let Some(client) = self.codex_client_for_role(req_role)
            {
                let _ = client.reply_server_request(
                    &pending.request_key,
                    pending.request.build_cancel_response("已随回合取消结清"),
                );
            }
        }
        let pending_pi_ids: Vec<String> = self
            .pending_pi_interactions
            .iter()
            .filter(|(_, p)| p.local_thread_id == thread_id)
            .map(|(iid, _)| iid.clone())
            .collect();
        for interaction_id in &pending_pi_ids {
            if let Some(pending) = self.pending_pi_interactions.remove(interaction_id)
                && let Some(client) = self.pi_clients.get(thread_id)
            {
                let _ = client.respond_extension_ui(pending.request.build_cancel_response());
            }
        }
        let pending_agy_ids: Vec<String> = self
            .pending_agy_interactions
            .iter()
            .filter(|(_, p)| p.local_thread_id == thread_id)
            .map(|(iid, _)| iid.clone())
            .collect();
        for interaction_id in &pending_agy_ids {
            if let Some(pending) = self.pending_agy_interactions.remove(interaction_id)
                && let Some(client) = self.agy_clients.get(thread_id)
            {
                let cancel = match &pending.kind {
                    PendingAgyInteractionKind::Permission(_) => {
                        AgyPermissionRequest::cancel_response()
                    }
                    PendingAgyInteractionKind::Elicitation(_) => {
                        AgyElicitationRequest::cancel_response()
                    }
                };
                let _ = client.reply_server_request(&pending.request_key, cancel);
            }
        }
        if let Some(ref turn) = active_turn
            && !turn.turn_id.trim().is_empty()
            && self
                .interrupt_codex_turn(
                    thread_id,
                    &turn.native_thread_id,
                    &turn.turn_id,
                    false,
                )
                .is_ok()
        {
            self.interrupting_turns
                .insert(thread_id.to_string(), turn.turn_id.clone());
        }
        if let Some(client) = self.pi_clients.get(thread_id) {
            let _ = client.cancel_all_pending_extension_ui();
            if active_pi_turn.is_some() || !pending_pi_ids.is_empty() {
                // R-012: record the aborted turn token so a late `AgentEnd` from the
                // aborted turn cannot delete or clobber a newly started `ActivePiTurn`.
                if let Some(ref stopped_pi) = active_pi_turn {
                    self.pi_aborted_turn_tokens
                        .entry(thread_id.to_string())
                        .or_default()
                        .push_back((stopped_pi.turn_token, stopped_pi.agent_started));
                }
                let _ = client.enqueue_abort();
            }
            self.touch_pi_activity(thread_id);
        }
        if let Some(client) = self.agy_clients.get(thread_id) {
            let _ = client.cancel_all_pending_server_requests();
            if active_agy_turn.is_some() || !pending_agy_ids.is_empty() {
                if let Some(ref stopped_agy) = active_agy_turn {
                    let aborted = self
                        .agy_aborted_prompt_ids
                        .entry(thread_id.to_string())
                        .or_default();
                    aborted.extend(stopped_agy.in_flight_prompt_ids.iter().copied());
                }
                if let Some(sid) = self.agy_session_ids.get(thread_id) {
                    let _ = client.session_cancel(sid);
                }
            }
            self.touch_agy_activity(thread_id);
        }
        if active_agy_turn.is_some() {
            self.settle_running_tools_for_thread(thread_id, now);
        }
        let settled = self.settle_thread_pending_interactions(thread_id, "已随回合取消结清", now);
        let force_stop = active_turn.is_some()
            || active_pi_turn.is_some()
            || active_agy_turn.is_some()
            || !settled.is_empty()
            || removed_queued > 0;
        if force_stop || self.context_runtime.in_flight_receipts.contains_key(thread_id) {
            // WO-160 (R3-P1-01): Active StopTurn permanently cancels any in-flight receipt and
            // pending handoff carrier (clearing persisted `pending_non_fact_body` /
            // `pending_replay_user_input_json` without creating a new `staged` receipt) while
            // preserving Watch wake recovery back to retryable `PendingDelivery`.
            self.settle_in_flight_receipt_with_kind(
                thread_id,
                context_sync::InFlightReceiptSettlementKind::ExplicitCancel,
                now,
            );
            let _ = self.revert_in_flight_watch_wake_to_pending(thread_id, effective_reason, now);
        }
        self.finish_stopped_turn(thread_id, force_stop, None, now);
        // WO-B: Deliver a real Cancelled terminal settlement to any watching parent(s)
        // instead of silently dropping armed watches when a target thread is explicitly stopped.
        self.settle_target_watches_unconditionally(
            thread_id,
            WatchTerminalOutcome::Cancelled,
            Some(effective_reason),
            now,
        );
        self.drain_pending_watches_for_parent(thread_id, now);
        self.drain_thread_mailbox_on_idle(thread_id, now);
    }

    fn emit_thread_prompt_anchors(&self, thread_id: &str) -> Result<(), String> {
        let anchors = self
            .db
            .list_thread_user_prompt_anchors(thread_id)
            .map_err(|e| e.to_string())?;
        self.emit(CoreEvent::ThreadPromptAnchorsLoaded {
            thread_id: thread_id.to_string(),
            anchors,
        });
        Ok(())
    }

    fn handle_select_thread_command(
        &mut self,
        thread_id: String,
        target_seq: Option<i64>,
        tail_limit: usize,
        now: i64,
    ) -> Result<Option<CoreEvent>, String> {
        self.close_active_remote_thread_view();
        self.handoff_state.prefix_load_gen =
            self.handoff_state.prefix_load_gen.saturating_add(1);
        let prefix_load_gen = self.handoff_state.prefix_load_gen;
        match self.db.get_thread_metadata(&thread_id, now) {
            Ok(Some(mut thread)) => {
                if let Ok(Some(session_file)) = self.db.get_thread_native_session_file(&thread_id) {
                    self.emit(CoreEvent::NativeSessionFileUpdated {
                        thread_id: thread_id.clone(),
                        native_session_file: Some(session_file),
                    });
                }
                if thread.harness.is_acp()
                    && let Some(confirmed_mode) = self
                        .agy_current_modes
                        .get(&thread_id)
                        .cloned()
                        .or_else(|| thread.permission_mode.clone())
                {
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: thread_id.clone(),
                        mode_id: confirmed_mode,
                    });
                } else if thread.harness == HarnessKind::Codex
                    && let Some(codex_mode) = thread
                        .permission_mode
                        .as_deref()
                        .and_then(crate::model::normalize_codex_permission_mode)
                {
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: thread_id.clone(),
                        mode_id: codex_mode,
                    });
                }
                let persisted_usage = self
                    .db
                    .load_thread_usage_metrics(&thread_id)
                    .ok()
                    .flatten();
                let mut pending_agy_usage_obs: Option<AgyTurnObservation> = None;
                let mut should_refresh_agy_quota = false;
                if thread.harness == HarnessKind::Agy {
                    pending_agy_usage_obs = Some(AgyTurnObservation {
                        active_model_id: thread.model_id.clone(),
                        acp_context_used: thread.turn_metrics.context_used_tokens,
                        acp_context_window: thread.turn_metrics.context_window_tokens,
                        prompt_usage: None,
                        host_ttft_ms: None,
                        host_stream_duration_ms: None,
                        turn_duration_ms: None,
                        previous_usage: persisted_usage.clone(),
                        is_turn_completion: false,
                    });
                    should_refresh_agy_quota = true;
                }
                let handoff_chain = self
                    .db
                    .load_handoff_chain_snapshot(&thread_id)
                    .ok()
                    .flatten();
                let is_chain_head = handoff_chain
                    .as_ref()
                    .is_some_and(|c| c.head_thread_id == thread_id && c.episodes.len() > 1);
                let page_res = match target_seq {
                    Some(seq) => self
                        .db
                        .load_transcript_window_covering_seq(&thread_id, seq, tail_limit),
                    None if is_chain_head => self.db.load_active_tail_episode_page(
                        handoff_chain.as_ref().expect("checked"),
                        tail_limit,
                        now,
                    ),
                    None => self.db.load_transcript_tail_to_latest_user(
                        &thread_id,
                        tail_limit,
                        MAX_INITIAL_USER_BACKFILL_ITEMS,
                    ),
                };
                page_res
                    .and_then(|tail_page| {
                        let draft = self.db.load_draft(Some(&thread_id))?;
                        thread.turn_changes = self.db.load_thread_turn_changes(&thread_id)?;
                        self.emit(CoreEvent::ThreadSelected {
                            thread,
                            tail_page,
                            draft,
                            usage: persisted_usage,
                        });
                        if let Ok(pinned_outputs) = self.db.list_thread_pinned_outputs(&thread_id) {
                            self.emit(CoreEvent::ThreadPinnedOutputsUpdated {
                                thread_id: thread_id.clone(),
                                pinned_outputs,
                            });
                        }
                        if is_chain_head
                            && let Some(chain) = handoff_chain
                        {
                            self.dispatch_handoff_prefix_load(
                                thread_id.clone(),
                                chain,
                                now,
                                prefix_load_gen,
                            );
                        }
                        if let Ok(inspector) =
                            self.build_thread_context_inspector_snapshot(&thread_id, now)
                        {
                            self.emit(CoreEvent::ThreadContextInspectorLoaded(inspector));
                        }
                        if let Some(obs) = pending_agy_usage_obs {
                            self.schedule_agy_usage_collect(&thread_id, obs, now);
                        }
                        if should_refresh_agy_quota {
                            self.trigger_agy_quota_refresh(false);
                        }
                        Ok(None)
                    })
                    .map_err(|e| e.to_string())
            }
            Ok(None) => Err(format!("thread '{thread_id}' not found")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Loads historical stitched handoff episodes for a selected chain head without blocking
    /// `CoreWorker` (`WO-186`):
    /// - For file-backed SQLite databases (`self.db.path().is_some()`), opens a concurrent WAL
    ///   read-only connection on a background worker thread and delivers the result via
    ///   `async_result_tx` so subsequent `LoadThreadPromptAnchors`, thread switches, and prompt
    ///   submissions are never head-of-line blocked.
    /// - For in-memory databases (`:memory:`), preserves synchronous fallback for unit tests.
    fn dispatch_handoff_prefix_load(
        &mut self,
        thread_id: String,
        chain: crate::model::HandoffChainSnapshot,
        now: i64,
        load_gen: u64,
    ) {
        self.prune_finished_handoff_prefix_workers();
        if let Some(db_path) = self.db.path().map(std::path::Path::to_path_buf) {
            let result_tx = self.async_result_tx.clone();
            let thread_id_bg = thread_id.clone();
            let chain_bg = chain.clone();
            match thread::Builder::new()
                .name("handoff-prefix-load".to_string())
                .spawn(move || {
                    if let Ok(ro_db) = WorkbenchDb::open_readonly(&db_path)
                        && let Ok(prefix_episodes) =
                            ro_db.load_stitched_prefix_episodes(&chain_bg, now)
                    {
                        let _ = result_tx.send(WorkerAsyncResult::HandoffChainPrefixLoaded {
                            load_gen,
                            thread_id: thread_id_bg,
                            chain: chain_bg,
                            stitched_prefix_episodes: prefix_episodes,
                        });
                    }
                }) {
                Ok(handle) => {
                    self.handoff_state.prefix_load_workers.push(handle);
                    return;
                }
                Err(_) => {
                    // OS thread spawn failed; fall through to synchronous load.
                }
            }
        }
        if let Ok(prefix_episodes) = self.db.load_stitched_prefix_episodes(&chain, now) {
            self.emit(CoreEvent::HandoffChainViewLoaded {
                thread_id,
                chain,
                stitched_prefix_episodes: prefix_episodes,
            });
        }
    }

    fn prune_finished_handoff_prefix_workers(&mut self) {
        let mut idx = 0;
        while idx < self.handoff_state.prefix_load_workers.len() {
            if self.handoff_state.prefix_load_workers[idx].is_finished() {
                let handle = self.handoff_state.prefix_load_workers.swap_remove(idx);
                let _ = handle.join();
            } else {
                idx += 1;
            }
        }
    }
}
