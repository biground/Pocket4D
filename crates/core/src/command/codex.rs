//! Codex client lifecycle, prompt dispatch, disconnect reconciliation, and recovery actions.

use super::*;

impl CoreWorker {
    pub(super) fn update_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let action_summary = crate::model::compact_action_summary(&summary);
        if action_summary.is_empty() {
            return;
        }
        // Never overwrite NeedsAttention while pending interactive approvals/questions remain.
        if self
            .pending_server_requests
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_turns.get_mut(local_tid) {
            if turn.last_action_summary == action_summary {
                return;
            }
            turn.last_action_summary.clone_from(&action_summary);
            turn.turn_metrics.clone()
        } else {
            self.db
                .get_thread_metadata(local_tid, now)
                .ok()
                .flatten()
                .map(|m| m.turn_metrics)
                .unwrap_or_else(TurnMetrics::empty)
        };
        let state = ThreadRunState::Running { action_summary };
        let _ = self
            .db
            .update_thread_state_and_metrics(local_tid, &state, &metrics, now);
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: local_tid.to_string(),
            state,
            turn_metrics: metrics,
        });
    }

    pub(super) fn ensure_codex_client(&mut self) -> Result<&CodexClient, HarnessError> {
        if self.codex_lifecycle.is_reclaiming() {
            return Err(HarnessError::new(
                "Codex 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        if self.codex_client.is_none() {
            let Some(ref factory) = self.codex_factory else {
                return Err(HarnessError::new("Codex 适配器未启用"));
            };
            let client = factory()?;
            client.initialize()?;
            self.codex_client = Some(client);
            self.codex_lifecycle.mark_active();
            self.attached_native_threads.clear();
            self.sample_and_emit_memory();
        }
        Ok(self.codex_client.as_ref().expect("codex client present"))
    }

    // Queue the request before allowing a subsequent launch, but never make
    // the event consumer wait behind its own full queue for an RPC response.
    pub(super) fn interrupt_codex_turn(
        &mut self,
        id: &str,
        native_id: &str,
        turn_id: &str,
        watchdog: bool,
    ) -> Result<(), String> {
        let role = self
            .context_runtime
            .active_turn_roles
            .get(id)
            .copied()
            .unwrap_or_else(|| self.codex_role_for_thread(id));
        let client = self
            .codex_client_for_role(role)
            .ok_or("Codex 未连接")?;
        let generation = client.connection_generation();
        let reply = client
            .enqueue_interrupt(native_id, turn_id)
            .map_err(|e| e.to_string())?;
        // Preserve immediate acknowledgement/error ordering for responsive
        // transports. Skip even the short grace period under backpressure.
        if !client.events().is_full()
            && let Some(result) = reply.wait(Duration::from_millis(20))
        {
            return result.map_err(|e| e.to_string());
        }
        self.pending_codex_interrupts.push(PendingCodexInterrupt {
            thread_id: id.to_owned(),
            turn_id: turn_id.to_owned(),
            generation,
            client_role: role,
            watchdog,
            deadline: Instant::now() + Duration::from_secs(if watchdog { 2 } else { 10 }),
            reply,
        });
        Ok(())
    }

    // The worker already ticks on every input and at least every 200ms while
    // connected. Poll replies here so disconnect never has to join a waiter.
    pub(super) fn poll_codex_interrupts(&mut self, now: i64) {
        let mut i = 0;
        while i < self.pending_codex_interrupts.len() {
            let pending = &self.pending_codex_interrupts[i];
            let result = pending.reply.wait(Duration::ZERO);
            if result.is_none() && Instant::now() < pending.deadline {
                i += 1;
                continue;
            }
            let pending = self.pending_codex_interrupts.swap_remove(i);
            if self
                .codex_client_for_role(pending.client_role)
                .is_none_or(|c| c.connection_generation() != pending.generation)
            {
                continue;
            }
            let error = match result {
                Some(Ok(())) => continue,
                Some(Err(err)) => err.to_string(),
                None => "Codex 中断请求超时".to_owned(),
            };
            let id = &pending.thread_id;
            if pending.watchdog {
                self.watchdog_interrupt_failed(id, &pending.turn_id, &error);
            } else if self.interrupting_turns.get(id) == Some(&pending.turn_id) {
                self.interrupting_turns.remove(id);
                self.drain_pending_watches_for_parent(id, now);
                self.drain_thread_mailbox_on_idle(id, now);
            }
        }
    }

    pub(super) fn shutdown_codex(&mut self) {
        if let Some(rx) = self.reclaim_done_rx.take() {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        if let Some(handle) = self.reclaim_worker.take() {
            let _ = handle.join();
        }
        if let Some(mut client) = self.codex_client.take() {
            let generation = client.connection_generation();
            self.pending_turn_launches.cancel_generation(generation);
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(3));
        }
        // WO-160 (P1-1): Strictly isolate `Standard` shutdown from any live `ReadOnlyReview`
        // client so a Standard disconnect/restart NEVER wipes in-flight review turns, launches,
        // attached native threads, or pending server requests.
        let review_gen = self.live_generation_for_role(CodexClientRole::ReadOnlyReview);
        if review_gen != 0 {
            self.pending_turn_launches
                .cancel_except_generation(review_gen);
            self.prune_finished_dispatch_workers();
        } else {
            self.pending_turn_launches.clear();
            for handle in std::mem::take(&mut self.codex_dispatch_workers) {
                let _ = handle.join();
            }
        }
        self.codex_lifecycle.finish_reclaim();
        self.codex_lifecycle.mark_stopped();

        let mut protected_review_tids: HashSet<String> = self
            .context_runtime
            .active_turn_roles
            .iter()
            .filter(|(_, r)| **r == CodexClientRole::ReadOnlyReview)
            .map(|(tid, _)| tid.clone())
            .collect();
        if review_gen != 0 {
            for tid in self.pending_turn_launches.pending_thread_ids() {
                protected_review_tids.insert(tid);
            }
            for tid in self.codex_hosted_threads.iter() {
                if self.codex_role_for_thread(tid) == CodexClientRole::ReadOnlyReview {
                    protected_review_tids.insert(tid.clone());
                }
            }
            for tid in self.compacting_threads.iter() {
                if self.codex_role_for_thread(tid) == CodexClientRole::ReadOnlyReview {
                    protected_review_tids.insert(tid.clone());
                }
            }
        }
        let review_native_sids: HashSet<String> = self
            .context_runtime
            .attached_native_thread_meta
            .iter()
            .filter(|(_, (r, _))| *r == CodexClientRole::ReadOnlyReview)
            .map(|(nid, _)| nid.clone())
            .collect();

        let removed_standard_tids: Vec<String> = self
            .active_turns
            .keys()
            .filter(|tid| !protected_review_tids.contains(*tid))
            .cloned()
            .collect();
        self.pending_codex_interrupts.retain(|p| {
            p.client_role == CodexClientRole::ReadOnlyReview
                || protected_review_tids.contains(&p.thread_id)
        });
        self.codex_hosted_threads
            .retain(|tid| protected_review_tids.contains(tid));
        self.compacting_threads
            .retain(|tid| protected_review_tids.contains(tid));
        self.context_runtime
            .pending_codex_compact_threads
            .retain(|_, (r, _)| *r == CodexClientRole::ReadOnlyReview);
        self.interrupting_turns
            .retain(|tid, _| protected_review_tids.contains(tid));
        self.active_background_tasks
            .retain(|tid, _| protected_review_tids.contains(tid));
        self.attached_native_threads
            .retain(|nid| review_native_sids.contains(nid));
        self.context_runtime
            .attached_native_thread_meta
            .retain(|_, (r, _)| *r == CodexClientRole::ReadOnlyReview);
        self.active_turns
            .retain(|tid, _| protected_review_tids.contains(tid));
        self.context_runtime
            .active_turn_roles
            .retain(|_, r| *r == CodexClientRole::ReadOnlyReview);
        for tid in removed_standard_tids {
            self.clear_child_turn_activity(&tid);
        }
        self.cancelled_codex_turns
            .retain(|tid, _| protected_review_tids.contains(tid));
        self.codex_cancelled_unconfirmed_launches
            .retain(|tid, _| protected_review_tids.contains(tid));
        self.pending_server_requests.retain(|iid, _| {
            self.context_runtime
                .pending_server_request_roles
                .get(iid)
                .copied()
                == Some(CodexClientRole::ReadOnlyReview)
        });
        self.context_runtime
            .pending_server_request_roles
            .retain(|_, r| *r == CodexClientRole::ReadOnlyReview);
        if protected_review_tids.is_empty() {
            self.shared.clear_deferred_codex_prompts();
        } else {
            self.shared
                .clear_deferred_codex_prompts_except(&protected_review_tids);
        }
    }

    pub(super) fn resolve_codex_permission_policy(
        &self,
        thread: &ThreadSummary,
    ) -> crate::model::CodexPermissionPolicy {
        match self.try_codex_role_for_thread(&thread.id) {
            Ok(CodexClientRole::ReadOnlyReview) | Err(_) => {
                return crate::model::codex_permission_policy(Some(
                    crate::model::CODEX_MODE_READ_ONLY_STRICT,
                ));
            }
            Ok(CodexClientRole::Standard) => {}
        }
        let mode = self
            .db
            .get_thread_permission_mode(&thread.id)
            .ok()
            .flatten()
            .or_else(|| thread.permission_mode.clone());
        crate::model::codex_permission_policy(mode.as_deref())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_codex_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
        prediction: Option<PredictionRequest>,
    ) {
        let _ = self.dispatch_codex_prompt_with_policy(
            thread,
            content,
            images,
            model_id,
            thinking_level,
            submitted_at,
            prediction,
            PromptSteerPolicy::Auto,
            &mut None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_codex_prompt_with_policy(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
        prediction: Option<PredictionRequest>,
        steer_policy: PromptSteerPolicy,
        pending_steer_reply: &mut Option<PendingRemoteSteerReply>,
    ) -> (bool, Option<String>) {
        self.cancel_prediction(&thread.id);
        let now = unix_epoch_ms();
        let client_role = match self.try_codex_role_for_thread(&thread.id) {
            Ok(role) => role,
            Err(reason) => {
                self.finalize_local_preflight_failure(
                    thread,
                    None,
                    "CodexSubmitPrompt",
                    &reason,
                    true,
                    now,
                );
                return (false, Some(reason));
            }
        };
        if !self.has_codex_factory_for_role(client_role) {
            if client_role == CodexClientRole::ReadOnlyReview {
                let reason =
                    "readonly_isolation_unverified: 独立只读验收 Codex 客户端未配置（禁止回落普通客户端）";
                self.finalize_local_preflight_failure(
                    thread,
                    None,
                    "CodexSubmitPrompt",
                    reason,
                    true,
                    now,
                );
                return (false, Some(reason.to_string()));
            }
            return (false, Some("Codex 客户端工厂未配置".to_string()));
        }
        self.prune_finished_dispatch_workers();
        let has_active_turn = self.active_turns.contains_key(&thread.id);
        if content.trim().is_empty() && images.is_empty() {
            let err = HarnessError::new("Codex prompt 不能为空（既无正文也无图片附件）");
            let err_msg = clean_diagnostic(&err.message);
            if has_active_turn {
                self.handle_codex_steer_error(thread, err, now);
            } else {
                self.handle_codex_dispatch_error(
                    thread,
                    content,
                    &images,
                    model_id.or_else(|| thread.model_id.clone()),
                    thinking_level.or(thread.thinking_level),
                    thread.native_session_id.clone(),
                    false,
                    err,
                    now,
                );
            }
            return (false, Some(err_msg));
        }
        let cwd = self
            .db
            .get_thread_working_dir(&thread.id)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(&thread.workspace_id).ok().flatten());
        // WO-160 (P1-08): Before any `thread/start` or `turn/start`, enforce that a ReadOnlyReview
        // thread with a pending verification contract dispatches strictly in `ver.execution_cwd`!
        if client_role == CodexClientRole::ReadOnlyReview {
            match self.db.get_pending_verification_for_review_thread(&thread.id) {
                Ok(Some(ver)) => {
                    let cwd_matches = cwd.as_deref().is_some_and(|actual| {
                        crate::store::paths_refer_to_same_dir(actual, &ver.execution_cwd)
                    });
                    if !cwd_matches {
                        let reason = format!(
                            "review_cwd_mismatch: 只读验收工作目录（{}）与执行目录（'{}'）不一致，已阻止向只读实例派发",
                            cwd.as_deref().unwrap_or("<none>"),
                            ver.execution_cwd
                        );
                        self.finalize_local_preflight_failure(
                            thread,
                            None,
                            "CodexSubmitPrompt",
                            &reason,
                            true,
                            now,
                        );
                        return (false, Some(reason));
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    let reason = format!(
                        "readonly_isolation_unverified: 无法校验只读验收目录契约（{err}），已阻止派发"
                    );
                    self.finalize_local_preflight_failure(
                        thread,
                        None,
                        "CodexSubmitPrompt",
                        &reason,
                        true,
                        now,
                    );
                    return (false, Some(reason));
                }
            }
        }
        let requested_model = model_id.or_else(|| thread.model_id.clone());
        let effective_thinking = thinking_level.or(thread.thinking_level);
        let (effective_model, effort) = match validate_codex_model_and_effort(
            &self.codex_catalog,
            requested_model.as_deref(),
            effective_thinking,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                let err_msg = clean_diagnostic(&err.message);
                if has_active_turn {
                    self.handle_codex_steer_error(thread, err, now);
                } else {
                    self.handle_codex_dispatch_error(
                        thread,
                        content,
                        &images,
                        requested_model,
                        effective_thinking,
                        thread.native_session_id.clone(),
                        false,
                        err,
                        now,
                    );
                }
                return (false, Some(err_msg));
            }
        };
        let mut prevalidated_local_images: Vec<String> = Vec::new();
        if !images.is_empty() {
            if let Err(err) = validate_codex_model_supports_images(
                &self.codex_catalog,
                effective_model.as_deref(),
            ) {
                let err_msg = clean_diagnostic(&err.message);
                if has_active_turn {
                    self.handle_codex_steer_error(thread, err, now);
                } else {
                    self.handle_codex_dispatch_error(
                        thread,
                        content,
                        &images,
                        effective_model,
                        effective_thinking,
                        thread.native_session_id.clone(),
                        false,
                        err,
                        now,
                    );
                }
                return (false, Some(err_msg));
            }
            match resolve_validated_local_image_paths(self.db.attachments_dir(), &images) {
                Ok(paths) => {
                    prevalidated_local_images = paths;
                }
                Err(err) => {
                    let err_msg = clean_diagnostic(&err.message);
                    if has_active_turn {
                        self.handle_codex_steer_error(thread, err, now);
                    } else {
                        self.handle_codex_dispatch_error(
                            thread,
                            content,
                            &images,
                            effective_model,
                            effective_thinking,
                            thread.native_session_id.clone(),
                            false,
                            err,
                            now,
                        );
                    }
                    return (false, Some(err_msg));
                }
            }
        }

        // M4-01 guard: enforce at most 1 pending turn launch per local thread before the active
        // turn's `turn_id` is confirmed, preventing cross-turn interleaving under concurrent
        // dispatch or rapid retries (must run before the pre-turn-id steer fallback).
        let has_confirmed_active_turn = self
            .active_turns
            .get(&thread.id)
            .is_some_and(|active| !active.turn_id.trim().is_empty());
        if !has_confirmed_active_turn && self.pending_turn_launches.has_pending(&thread.id) {
            let watch_failure_action = self.revert_in_flight_watch_wake_to_pending(
                &thread.id,
                "父会话已有正在启动的 Codex 回合",
                now,
            );
            if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-launch-guard",
                    "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                    now,
                );
            }
            return (
                false,
                Some("当前会话已有正在启动的 Codex 回合，暂无法插话".to_string()),
            );
        }

        // P1-1 (`C-02`, `WO-211B` R2-P1-01): if this Codex thread already has an active,
        // non-interrupting turn, steer it in place via `turn/steer` (or queue cleanly while
        // compacting / pre-turn-id — EXCEPT under `PromptSteerPolicy::RequireSteer`, which
        // must fail explicitly rather than enqueueing into the deferred new-turn queue).
        if steer_policy != PromptSteerPolicy::ForbidSteer
            && let Some((native_tid, expected_turn_id)) = self
                .active_turns
                .get(&thread.id)
                .map(|active| (active.native_thread_id.clone(), active.turn_id.clone()))
            && !self.interrupting_turns.contains_key(&thread.id)
        {
            if self.compacting_threads.contains(&thread.id) || expected_turn_id.trim().is_empty() {
                if steer_policy == PromptSteerPolicy::RequireSteer {
                    let reason = if self.compacting_threads.contains(&thread.id) {
                        "当前 Codex 会话正在压缩上下文，无法执行显式插话"
                    } else {
                        "当前 Codex 回合尚未确认 turn_id，无法执行显式插话"
                    };
                    self.handle_codex_steer_error(thread, HarnessError::new(reason), now);
                    return (false, Some(reason.to_string()));
                }
                self.shared.enqueue_deferred_codex_prompt(
                    thread.id.clone(),
                    QueuedCodexPrompt {
                        prediction: None,
                        thread: thread.clone(),
                        content: content.to_string(),
                        images,
                        model_id: effective_model,
                        thinking_level: effective_thinking,
                        submitted_at,
                    },
                );
                return (true, None);
            }
            // P2-R3-01 (WO-211A): Reuse the validated local image paths from the synchronous
            // preflight check above instead of re-reading and re-hashing every file a second time.
            let local_images = prevalidated_local_images;
            let input_items = match build_codex_turn_input_items(content, &local_images) {
                Ok(items) => items,
                Err(err) => {
                    let err_msg = clean_diagnostic(&err.message);
                    self.handle_codex_steer_error(thread, err, now);
                    return (false, Some(err_msg));
                }
            };
            let rpc = match self
                .ensure_codex_client_for_role(client_role)
                .and_then(CodexClient::rpc_handle)
            {
                Ok(rpc) => rpc,
                Err(err) => {
                    let err_msg = clean_diagnostic(&err.message);
                    if is_transport_disconnect_error(&err) {
                        self.handle_codex_dispatch_error(
                            thread,
                            content,
                            &images,
                            effective_model,
                            effective_thinking,
                            Some(native_tid),
                            false,
                            err,
                            now,
                        );
                    } else {
                        self.handle_codex_steer_error(thread, err, now);
                    }
                    return (false, Some(err_msg));
                }
            };
            let result_tx = self.async_result_tx.clone();
            let thread_owned = thread.clone();
            let content_owned = content.to_string();
            let pending_remote_reply = if steer_policy == PromptSteerPolicy::RequireSteer {
                let taken = pending_steer_reply.take();
                if let Some(reply) = taken {
                    if reply.is_caller_gone() {
                        reply.disarm();
                        return (false, None);
                    }
                    if reply.is_expired() {
                        reply.reply_steer_failed("Codex 插话等待超时，未派发");
                        return (false, None);
                    }
                    Some(reply)
                } else {
                    None
                }
            } else {
                None
            };
            let steer_timeout = if steer_policy == PromptSteerPolicy::RequireSteer {
                pending_remote_reply
                    .as_ref()
                    .map(PendingRemoteSteerReply::remaining_budget)
                    .unwrap_or(REMOTE_REQUIRE_STEER_TIMEOUT)
            } else {
                crate::harness::codex::DEFAULT_RPC_TIMEOUT
            };
            let handle = thread::Builder::new()
                .name("codex-turn-steer".to_string())
                .spawn(move || {
                    let res = rpc.turn_steer_with_timeout(
                        &native_tid,
                        &expected_turn_id,
                        input_items,
                        steer_timeout,
                    );
                    let _ = result_tx.send(WorkerAsyncResult::CodexTurnSteered {
                        thread: thread_owned,
                        native_tid,
                        expected_turn_id,
                        content: content_owned,
                        images,
                        effective_model,
                        effective_thinking,
                        submitted_at,
                        steer_policy,
                        pending_remote_reply,
                        result: res,
                    });
                })
                .expect("failed to spawn codex-turn-steer worker");
            self.codex_dispatch_workers.push(handle);
            return (true, None);
        }
        if steer_policy == PromptSteerPolicy::RequireSteer {
            return (
                false,
                Some("当前 Codex 会话没有可插话的运行中回合".to_string()),
            );
        }
        if steer_policy == PromptSteerPolicy::ForbidSteer
            && self.active_turns.contains_key(&thread.id)
        {
            return (false, None);
        }

        // M4-01 guard: enforce at most 1 pending turn launch per local thread to prevent
        // cross-turn interleaving under concurrent dispatch or rapid retries.
        if self.pending_turn_launches.has_pending(&thread.id) {
            let watch_failure_action = self.revert_in_flight_watch_wake_to_pending(
                &thread.id,
                "父会话已有正在启动的 Codex 回合",
                now,
            );
            if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-launch-guard",
                    "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                    now,
                );
            }
            return (false, None);
        }

        let rpc = match self
            .ensure_codex_client_for_role(client_role)
            .and_then(CodexClient::rpc_handle)
        {
            Ok(rpc) => rpc,
            Err(err) => {
                if client_role == CodexClientRole::ReadOnlyReview {
                    let _ = self
                        .db
                        .finalize_pending_verification_unchecked_for_review_thread(
                            &thread.id,
                            &err.message,
                            now,
                        );
                    self.finalize_local_preflight_failure(
                        thread,
                        None,
                        "CodexSubmitPrompt",
                        &err.message,
                        true,
                        now,
                    );
                    return (false, None);
                }
                self.handle_codex_dispatch_error(
                    thread,
                    content,
                    &images,
                    effective_model,
                    effective_thinking,
                    None,
                    false,
                    err,
                    now,
                );
                return (false, None);
            }
        };

        let launch = match self
            .pending_turn_launches
            .begin_launch(&thread.id, rpc.connection_generation())
        {
            Ok(token) => token,
            Err(_) => {
                let watch_failure_action = self.revert_in_flight_watch_wake_to_pending(
                    &thread.id,
                    "父会话已有正在启动的 Codex 回合",
                    now,
                );
                if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "codex-launch-guard",
                        "当前会话已有正在启动的 Codex 回合，已拒绝并发重复启动以防串轮。".to_string(),
                        now,
                    );
                }
                return (false, None);
            }
        };
        if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
            wake.codex_launch_id = Some(launch.launch_id);
        }
        if let Some(wake) = self.in_flight_timer_wakes.get_mut(&thread.id) {
            wake.codex_launch_id = Some(launch.launch_id);
        }

        // WO-160 (R3-P1-02): If the thread's frozen native Codex prefix was invalidated (e.g.
        // project deleted), refuse resuming the stale native thread and force a clean rotation
        // (`native_epoch += 1` + fresh `thread/start` with clean `developerInstructions`).
        let prefix_invalidated = self
            .db
            .get_thread_context_state(&thread.id)
            .ok()
            .flatten()
            .and_then(|st| st.native_prefix_invalidated_reason)
            .is_some();
        let existing_native = if prefix_invalidated {
            if let Some(ref old_sid) = thread.native_session_id {
                self.attached_native_threads.remove(old_sid);
            }
            let _ = self.db.clear_thread_native_session_for_relay(&thread.id, now);
            let _ = self
                .db
                .advance_thread_native_epoch_for_relay(&thread.id, None, now);
            None
        } else {
            thread.native_session_id.clone()
        };
        let rpc_gen = rpc.connection_generation();
        let already_attached = existing_native.as_ref().is_some_and(|id| {
            let meta_ok = self
                .context_runtime
                .attached_native_thread_meta
                .get(id)
                .is_some_and(|&(r, g)| r == client_role && g == rpc_gen);
            let legacy_ok = client_role == CodexClientRole::Standard
                && self.attached_native_threads.contains(id);
            let readonly_ok = client_role != CodexClientRole::ReadOnlyReview
                || self
                    .context_runtime
                    .verified_strict_readonly_threads
                    .contains(&(id.clone(), rpc_gen));
            (meta_ok || legacy_ok) && readonly_ok
        });

        let effective_content = content.to_string();

        if already_attached && let Some(native_tid) = existing_native {
            self.spawn_codex_turn_start(
                client_role,
                rpc,
                thread.clone(),
                native_tid,
                effective_content,
                images,
                effective_model,
                effective_thinking,
                effort,
                cwd,
                launch,
                prediction,
            );
            return (false, None);
        }

        // Compute frozen `developerInstructions` ONLY for brand-new `thread/start` (`T-04`);
        // `thread/resume` intentionally omits resetting `developerInstructions`.
        let frozen_developer_instructions = if existing_native.is_none() {
            match self.build_frozen_prefix_for_thread(
                &thread.id,
                &thread.workspace_id,
                HarnessKind::Codex,
                now,
            ) {
                Ok(prefix_rec) => {
                    let _ = self.db.bind_thread_frozen_prefix(
                        &thread.id,
                        Some(&prefix_rec.prefix_hash),
                        None,
                        None,
                        now,
                    );
                    Some(prefix_rec.content)
                }
                Err(reason) => {
                    let live_gen = self.live_generation_for_role(client_role);
                    self.pending_turn_launches
                        .complete(&thread.id, launch, live_gen);
                    self.finalize_local_preflight_failure(
                        thread,
                        None,
                        "CodexSubmitPrompt",
                        &reason,
                        true,
                        now,
                    );
                    return (false, None);
                }
            }
        } else {
            None
        };

        // Non-blocking Phase 1: run `thread/start` or `thread/resume` off the CoreWorker loop
        // so inbound `item/tool/call`, approvals, and control-plane `oneshot` calls never deadlock.
        let policy = self.resolve_codex_permission_policy(thread);
        let approval_policy = policy.approval_policy_owned();
        let approvals_reviewer = policy.approvals_reviewer_owned();
        let sandbox = policy.sandbox_start_owned();
        let result_tx = self.async_result_tx.clone();
        let thread_owned = thread.clone();
        let content_owned = effective_content;
        let model_for_rpc = effective_model.clone();
        let cwd_for_rpc = cwd.clone();
        let handle = thread::Builder::new()
            .name("codex-thread-prepare".to_string())
            .spawn(move || {
                let res = match existing_native {
                    Some(native_id) => {
                        let resume_req = ThreadResumeRequest {
                            thread_id: native_id.clone(),
                            cwd: cwd_for_rpc,
                            model: model_for_rpc,
                            exclude_turns: true,
                            approval_policy,
                            approvals_reviewer,
                            sandbox,
                        };
                        let resumed_res = match rpc.thread_resume(&resume_req) {
                            Ok(resumed) => Ok(resumed),
                            Err(err) => {
                                let kind = classify_codex_resume_error(&err, &native_id);
                                match kind {
                                    CodexResumeErrorKind::Archived => {
                                        match rpc.thread_unarchive(&native_id) {
                                            Ok(_) => rpc.thread_resume(&resume_req).map_err(|retry_err| {
                                                let retry_kind =
                                                    classify_codex_resume_error(&retry_err, &native_id);
                                                HarnessError {
                                                    message: format_codex_resume_error_message(
                                                        retry_kind,
                                                        &retry_err,
                                                    ),
                                                    rpc_code: retry_err.rpc_code,
                                                }
                                            }),
                                            Err(uerr)
                                                if is_codex_already_unarchived_error(&uerr) =>
                                            {
                                                rpc.thread_resume(&resume_req).map_err(|retry_err| {
                                                    let retry_kind = classify_codex_resume_error(
                                                        &retry_err,
                                                        &native_id,
                                                    );
                                                    HarnessError {
                                                        message: format_codex_resume_error_message(
                                                            retry_kind,
                                                            &retry_err,
                                                        ),
                                                        rpc_code: retry_err.rpc_code,
                                                    }
                                                })
                                            }
                                            Err(uerr) => Err(HarnessError {
                                                message: format_codex_resume_error_message(
                                                    CodexResumeErrorKind::Archived,
                                                    &uerr,
                                                ),
                                                rpc_code: uerr.rpc_code,
                                            }),
                                        }
                                    }
                                    CodexResumeErrorKind::ActiveWriter
                                    | CodexResumeErrorKind::Closing => {
                                        thread::sleep(Duration::from_millis(300));
                                        rpc.thread_resume(&resume_req).map_err(|retry_err| {
                                            let retry_kind =
                                                classify_codex_resume_error(&retry_err, &native_id);
                                            let effective_kind = if retry_kind
                                                == CodexResumeErrorKind::Other
                                            {
                                                kind
                                            } else {
                                                retry_kind
                                            };
                                            HarnessError {
                                                message: format_codex_resume_error_message(
                                                    effective_kind,
                                                    &retry_err,
                                                ),
                                                rpc_code: retry_err.rpc_code,
                                            }
                                        })
                                    }
                                    CodexResumeErrorKind::NoRollout => Err(HarnessError {
                                        message: format_codex_resume_error_message(
                                            CodexResumeErrorKind::NoRollout,
                                            &err,
                                        ),
                                        rpc_code: err.rpc_code,
                                    }),
                                    CodexResumeErrorKind::Other => Err(err),
                                }
                            }
                        };
                        resumed_res.map(|resumed| {
                            let latency_ms = submitted_at.elapsed().as_millis() as u64;
                            CodexPreparedThread {
                                native_tid: resumed.thread_id.clone(),
                                cold_resume_info: Some((resumed.thread_id, latency_ms)),
                                newly_started: false,
                                reported_permission_mode: resumed.reported_permission_mode,
                                reported_permissions: resumed.reported_permissions,
                                reported_model: resumed.model,
                            }
                        })
                    }
                    None => {
                        let tools = if client_role == CodexClientRole::ReadOnlyReview {
                            readonly_review_dynamic_tools()
                        } else {
                            default_workbench_dynamic_tools()
                        };
                        rpc.thread_start(&ThreadStartRequest {
                            cwd: cwd_for_rpc,
                            model: model_for_rpc,
                            approval_policy,
                            approvals_reviewer,
                            sandbox,
                            developer_instructions: frozen_developer_instructions,
                            dynamic_tools: tools,
                        })
                        .map(|started| CodexPreparedThread {
                            native_tid: started.thread_id,
                            cold_resume_info: None,
                            newly_started: true,
                            reported_permission_mode: started.reported_permission_mode,
                            reported_permissions: started.reported_permissions,
                            reported_model: started.model,
                        })
                    }
                };
                let _ = result_tx.send(WorkerAsyncResult::CodexThreadPrepared {
                    client_role,
                    prediction,
                    thread: thread_owned,
                    content: content_owned,
                    images,
                    effective_model,
                    effective_thinking,
                    effort,
                    cwd,
                    launch,
                    result: res,
                });
            })
            .expect("failed to spawn codex-thread-prepare worker");
        self.codex_dispatch_workers.push(handle);
        (false, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_codex_turn_start(
        &mut self,
        client_role: CodexClientRole,
        rpc: CodexRpcHandle,
        thread: ThreadSummary,
        native_tid: String,
        content: String,
        images: Vec<ImageAttachment>,
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        effort: Option<String>,
        cwd: Option<String>,
        launch: PendingTurnLaunch,
        prediction: Option<PredictionRequest>,
    ) {
        // WO-160 (T-21 / R3-P1-03): Assemble dynamic context envelope (pinned facts / Band 0 /
        // relay excerpt) strictly at this final send point AFTER `CodexThreadPrepared` returns,
        // staging a `fact_delivery_receipt` and promoting `staged -> dispatched` BEFORE writing
        // `turn/start` onto the wire!
        let dispatch_now = unix_epoch_ms();
        let prepared_wire = match self.prepare_final_wire_payload_and_stage_receipt(
            &thread,
            &content,
            Some(&native_tid),
            Some(launch.connection_generation as i64),
            dispatch_now,
        ) {
            Ok(p) => p,
            Err(reason) => {
                let live_gen = self.live_generation_for_role(client_role);
                self.pending_turn_launches
                    .complete(&thread.id, launch, live_gen);
                self.finalize_local_preflight_failure(
                    &thread,
                    None,
                    "CodexSubmitPrompt",
                    &reason,
                    true,
                    dispatch_now,
                );
                return;
            }
        };
        let images = merge_recovered_images(prepared_wire.recovered_images, images);
        let content = prepared_wire.wire_content;

        let local_images =
            match resolve_validated_local_image_paths(self.db.attachments_dir(), &images) {
                Ok(paths) => paths,
                Err(err) => {
                    let live_gen = self.live_generation_for_role(client_role);
                    self.pending_turn_launches
                        .complete(&thread.id, launch, live_gen);
                    self.finalize_local_preflight_failure(
                        &thread,
                        prepared_wire.staged_receipt.as_ref(),
                        "CodexSubmitPrompt",
                        &err.message,
                        true,
                        dispatch_now,
                    );
                    return;
                }
            };
        let image_sha256s: Vec<String> = images.iter().map(|img| img.sha256.clone()).collect();

        // WO-166: Never append legacy `[SB1:<nonce>]` suffix to new user turns.
        let prediction = prediction.filter(|req| self.prediction_is_current(&thread.id, req));
        if let Err(reason) = self.mark_receipt_dispatched_before_wire(
            &thread.id,
            prepared_wire.staged_receipt,
            Some(&native_tid),
            Some(launch.connection_generation as i64),
            None,
            dispatch_now,
        ) {
            let live_gen = self.live_generation_for_role(client_role);
            self.pending_turn_launches
                .complete(&thread.id, launch, live_gen);
            self.finalize_local_preflight_failure(
                &thread,
                None,
                "CodexSubmitPrompt",
                &reason,
                true,
                dispatch_now,
            );
            return;
        }
        self.codex_hosted_threads.insert(thread.id.clone());
        self.interrupting_turns.remove(&thread.id);
        self.native_to_local_thread
            .insert(native_tid.clone(), thread.id.clone());

        let metrics = TurnMetrics {
            elapsed_secs: Some(0),
            context_used_tokens: thread.turn_metrics.context_used_tokens,
            context_window_tokens: thread.turn_metrics.context_window_tokens,
        };
        let initial_summary = "Codex 正在思考与执行…".to_string();
        // Pre-register `active_turns` BEFORE `turn/start` returns so early `turn/started` /
        // streaming notifications emitted by the reader thread immediately map to this turn.
        // Defer emitting `ThreadStateUpdated(Running)` until `turn_id` is confirmed by either
        // `CodexTurnStarted` or `CodexEvent::TurnStarted`.
        self.active_turns.insert(
            thread.id.clone(),
            ActiveCodexTurn {
                connection_generation: launch.connection_generation,
                launch_id: launch.launch_id,
                native_thread_id: native_tid.clone(),
                turn_id: String::new(),
                prompt_text: content.clone(),
                images: images.clone(),
                image_sha256s,
                model_id: effective_model.clone(),
                thinking_level: effective_thinking,
                started_at: Instant::now(),
                first_output_at: None,
                stream_meter: StreamGenerationMeter::new(),
                last_elapsed_secs: 0,
                last_action_summary: initial_summary,
                turn_metrics: metrics,
                prediction: TurnPrediction::new(prediction),
                early_events: Vec::new(),
                in_flight_reasoning: HashMap::new(),
                in_flight_tool_output: HashMap::new(),
                pending_file_previews: HashMap::new(),
                confirmed_file_changes: Vec::new(),
            },
        );
        self.context_runtime
            .active_turn_roles
            .insert(thread.id.clone(), client_role);
        self.record_child_turn_activity(&thread.id);

        let result_tx = self.async_result_tx.clone();
        if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id)
            && wake.codex_launch_id.is_none_or(|lid| lid == launch.launch_id)
        {
            wake.dispatch_attempted = true;
        }
        if let Some(wake) = self.in_flight_timer_wakes.get_mut(&thread.id)
            && wake.codex_launch_id.is_none_or(|lid| lid == launch.launch_id)
        {
            wake.dispatch_attempted = true;
        }
        let policy = self.resolve_codex_permission_policy(&thread);
        let req = TurnStartRequest {
            thread_id: native_tid.clone(),
            input_text: content.clone(),
            local_images,
            model: effective_model.clone(),
            effort,
            cwd,
            approval_policy: policy.approval_policy_owned(),
            approvals_reviewer: policy.approvals_reviewer_owned(),
            sandbox_policy: policy.turn_sandbox_policy,
        };
        let handle = thread::Builder::new()
            .name("codex-turn-start".to_string())
            .spawn(move || {
                let res = rpc.turn_start(&req);
                let _ = result_tx.send(WorkerAsyncResult::CodexTurnStarted {
                    client_role,
                    thread,
                    native_tid,
                    content,
                    images,
                    effective_model,
                    effective_thinking,
                    launch,
                    result: res,
                });
            })
            .expect("failed to spawn codex-turn-start worker");
        self.codex_dispatch_workers.push(handle);
    }

    /// Records a non-fatal `turn/steer` error while an active Codex turn is still running
    /// without marking the thread `Idle` or terminating any active delegation (`WO-093`, `B4`).
    pub(super) fn handle_codex_steer_error(
        &mut self,
        thread: &ThreadSummary,
        err: HarnessError,
        now: i64,
    ) {
        let message = clean_diagnostic(&err.message);
        let _ = self.db.append_journal_event(
            Some(&thread.id),
            "codex.turn.steer_error",
            &serde_json::json!({ "message": message }).to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &thread.id,
            "codex-steer-err",
            format!("Codex 插话失败（当前回合继续执行）：{}", message),
            now,
        );
        self.emit(CoreEvent::Error {
            operation: "CodexTurnSteer".into(),
            message,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_codex_dispatch_error(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: &[ImageAttachment],
        effective_model: Option<String>,
        effective_thinking: Option<ThinkingLevel>,
        established_native_tid: Option<String>,
        turn_start_attempted: bool,
        err: HarnessError,
        now: i64,
    ) {
        let message = clean_diagnostic(&err.message);
        self.clear_child_turn_activity(&thread.id);
        self.on_long_session_compaction_finished(&thread.id, false, now);
        let idle = ThreadRunState::Idle;
        let _ = self.db.update_thread_state_and_metrics(
            &thread.id,
            &idle,
            &thread.turn_metrics,
            now,
        );
        self.emit(CoreEvent::ThreadStateUpdated {
            thread_id: thread.id.clone(),
            state: idle,
            turn_metrics: thread.turn_metrics.clone(),
        });
        // M1-09 + WO-160 (R3-P1-03 / R4-P1-02): Three-category failure routing.
        // Category 3 (unknown acceptance after wire write): NEVER mark delegation/watch `Failed`
        // and NEVER trigger automatic Schedule fallback or re-dispatch!
        let is_unknown_acceptance =
            turn_start_attempted && is_unknown_acceptance_transport_error(&err);
        self.settle_in_flight_receipt_on_error(&thread.id, is_unknown_acceptance, now);
        let watch_failure_action = if is_unknown_acceptance {
            self.mark_scheduled_run_unknown_acceptance(&thread.id);
            self.fail_in_flight_watch_wake_undeliverable(
                &thread.id,
                &format!(
                    "Codex 唤醒派发途中连接异常，受理未知（未自动重发）：{}",
                    message
                ),
                now,
            );
            WatchWakeFailureAction::NotAWatchWake
        } else {
            self.revert_in_flight_watch_wake_to_pending(&thread.id, &message, now)
        };
        let is_review_role =
            self.codex_role_for_thread(&thread.id) == CodexClientRole::ReadOnlyReview;
        if is_unknown_acceptance {
            if is_review_role {
                let _ = self
                    .db
                    .finalize_pending_verification_unchecked_for_review_thread(
                        &thread.id,
                        &format!("只读验收回合派发异常且受理未知（{message}），终裁 unchecked"),
                        now,
                    );
            }
            if is_transport_disconnect_error(&err)
                && let Some(native_tid) = established_native_tid
            {
                let check = PendingDisconnectCheck {
                    thread_id: thread.id.clone(),
                    native_session_id: native_tid.clone(),
                    prompt_text: content.to_string(),
                    image_sha256s: images.iter().map(|img| img.sha256.clone()).collect(),
                    images: images.to_vec(),
                    expected_turn_id: None,
                    prior_turn_id: self.last_completed_turn_ids.get(&thread.id).cloned(),
                    model_id: effective_model,
                    thinking_level: effective_thinking,
                    disconnect_reason: message.clone(),
                };
                self.record_delegation_unknown_dispatch_for_child(&thread.id, &message, now);
                self.pending_disconnect_checks
                    .insert(thread.id.clone(), check);
                let _ = self.db.append_journal_event(
                    Some(&thread.id),
                    "codex.disconnect.check_pending",
                    &serde_json::json!({
                        "native_session_id": native_tid,
                        "expected_turn_id": serde_json::Value::Null,
                        "reason": message,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-disconnect-check",
                    format!(
                        "Codex 在派发回合途中连接断开（{}），未自动重发；请点击「核对并恢复」查询原生记录确认是否已受理。",
                        message
                    ),
                    now,
                );
                self.emit(CoreEvent::DisconnectCheckPending {
                    thread_id: thread.id.clone(),
                    native_session_id: native_tid,
                    prompt_text: strip_prediction_instruction(content),
                    expected_turn_id: None,
                    reason: message.clone(),
                });
                if is_review_role {
                    self.shutdown_codex_review();
                } else {
                    self.shutdown_codex();
                }
                self.sample_and_emit_memory();
                if self.has_any_target_watch(&thread.id) {
                    self.reconcile_codex_disconnect_for_watched_thread(
                        &thread.id,
                        &message,
                        now,
                    );
                }
            } else {
                // Non-disconnect post-send unknown error (e.g. response timeout or missing turn.id):
                // still record UnknownDispatch and do NOT settle delegation/watch as Failed!
                // Settle any active scheduled task run with `unknown_acceptance = true` so fallback
                // is strictly skipped and `ScheduledTaskRunsUpdated` is emitted (`R-223` P1-2).
                self.record_delegation_unknown_dispatch_for_child(&thread.id, &message, now);
                self.settle_scheduled_task_run_for_thread(
                    &thread.id,
                    WatchTerminalOutcome::Failed,
                    Some(&message),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread.id,
                    "codex-unknown-acceptance",
                    format!(
                        "Codex 派发后受理状态未知（{}），已禁止自动重发与误结失败，请核对原生记录。",
                        message
                    ),
                    now,
                );
            }
            return;
        }
        // WO-160 (P1-4): When an independent review turn fails or is explicitly rejected at
        // `turn/start` (Category 2), immediately finalize any pending verification as `unchecked`
        // so it can never remain stranded at `pending` with no future `TurnCompleted`.
        if is_review_role {
            let _ = self
                .db
                .finalize_pending_verification_unchecked_for_review_thread(
                    &thread.id,
                    &format!("只读验收回合启动失败/被拒绝（{message}），终裁 unchecked"),
                    now,
                );
        }
        self.record_delegation_terminal_for_child(
            &thread.id,
            DelegationPhase::Failed,
            Some(&message),
            now,
        );
        self.on_target_thread_terminal(
            &thread.id,
            WatchTerminalOutcome::Failed,
            Some(&message),
            now,
        );
        if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
            let ts = crate::store::format_transcript_timestamp_label(now, now);
            let notice = TranscriptItem::system_notice(
                self.next_notice_id("codex-err"),
                format!("Codex 启动/派发失败：{}", message),
                ts,
            );
            if let Ok(item_seq) = self.db.append_transcript_item(&thread.id, &notice, now) {
                self.emit(CoreEvent::TranscriptItemAppended {
                    thread_id: thread.id.clone(),
                    item: SequencedTranscriptItem {
                        item_seq,
                        item: notice,
                    },
                });
            }
        }
        self.emit(CoreEvent::Error {
            operation: "CodexSubmitPrompt".into(),
            message,
        });
    }

    pub(super) fn resolve_local_thread_id(&mut self, native_thread_id: &str) -> Option<String> {
        if let Some(local) = self.native_to_local_thread.get(native_thread_id) {
            return Some(local.clone());
        }
        if native_thread_id.is_empty() {
            return None;
        }
        if let Ok(Some(local)) = self
            .db
            .find_thread_id_by_harness_and_native_session(HarnessKind::Codex, native_thread_id)
        {
            self.native_to_local_thread
                .insert(native_thread_id.to_string(), local.clone());
            return Some(local);
        }
        None
    }

    #[cfg(test)]
    pub(super) fn handle_codex_disconnect(
        &mut self,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        self.handle_codex_disconnect_for_role(CodexClientRole::Standard, reason, recent_stderr, now);
    }

    /// Role-isolated disconnect handler (`WO-160`, `R3-P0-01`): cleans up ONLY the disconnecting
    /// `CodexClientRole` without ever disturbing in-flight turns on the sibling client!
    pub(super) fn handle_codex_disconnect_for_role(
        &mut self,
        role: CodexClientRole,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        let reason = clean_diagnostic(&reason);
        let disconnected_gen = self.live_generation_for_role(role);
        // WO-160 (P1-07): Capture every thread awaiting Codex `thread/compact/start` completion
        // on this disconnecting role BEFORE shutting down, even when it has no active turn!
        let mut disconnected_compacting_threads: HashSet<String> = self
            .context_runtime
            .pending_codex_compact_threads
            .iter()
            .filter(|(_, (r, _))| *r == role)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in &self.compacting_threads {
            if self.codex_role_for_thread(tid) == role {
                disconnected_compacting_threads.insert(tid.clone());
            }
        }
        for tid in &disconnected_compacting_threads {
            self.context_runtime
                .pending_codex_compact_threads
                .remove(tid);
            self.compacting_threads.remove(tid);
        }
        let mut affected_threads: HashSet<String> = self
            .active_turns
            .keys()
            .filter(|tid| {
                self.context_runtime
                    .active_turn_roles
                    .get(*tid)
                    .copied()
                    .unwrap_or(CodexClientRole::Standard)
                    == role
            })
            .cloned()
            .collect();
        if disconnected_gen != 0 {
            for tid in self.pending_turn_launches.cancel_generation(disconnected_gen) {
                affected_threads.insert(tid);
            }
        } else if role == CodexClientRole::Standard {
            for tid in self.pending_turn_launches.clear() {
                affected_threads.insert(tid);
            }
        }
        let role_req_ids: Vec<String> = self
            .pending_server_requests
            .iter()
            .filter(|(iid, _)| {
                self.context_runtime
                    .pending_server_request_roles
                    .get(*iid)
                    .copied()
                    .unwrap_or(CodexClientRole::Standard)
                    == role
            })
            .map(|(iid, _)| iid.clone())
            .collect();
        for iid in role_req_ids {
            self.context_runtime.pending_server_request_roles.remove(&iid);
            if let Some(pending) = self.pending_server_requests.remove(&iid) {
                affected_threads.insert(pending.local_thread_id);
            }
        }
        let mut codex_watch_parents: Vec<String> = self
            .in_flight_watch_wakes
            .iter()
            .filter(|(tid, w)| {
                w.harness == HarnessKind::Codex && self.codex_role_for_thread(tid) == role
            })
            .map(|(tid, _)| tid.clone())
            .collect();
        for (tid, w) in &self.in_flight_timer_wakes {
            if w.harness == HarnessKind::Codex
                && self.codex_role_for_thread(tid) == role
                && !codex_watch_parents.contains(tid)
            {
                codex_watch_parents.push(tid.clone());
            }
        }
        for tid in codex_watch_parents {
            self.handle_in_flight_watch_wake_on_disconnect(&tid, "Codex", &reason, now);
        }
        let mut remaining_turns = HashMap::new();
        for tid in &affected_threads {
            self.cancelled_codex_turns.remove(tid);
            self.codex_cancelled_unconfirmed_launches.remove(tid);
            self.context_runtime.active_turn_roles.remove(tid);
            if let Some(turn) = self.active_turns.remove(tid) {
                remaining_turns.insert(tid.clone(), turn);
            }
        }
        let disconnecting_auto_compacts: Vec<String> = affected_threads.iter().cloned().collect();
        for tid in disconnecting_auto_compacts {
            self.on_long_session_compaction_finished(&tid, false, now);
            if role == CodexClientRole::ReadOnlyReview {
                let _ = self
                    .db
                    .finalize_pending_verification_unchecked_for_review_thread(
                        &tid,
                        &format!("只读验收客户端断开（{reason}），终裁 unchecked"),
                        now,
                    );
            }
        }

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", clean_stderr(&recent_stderr))
        };

        let full_reason = format!("{reason}{suffix}");
        let mut pending_checks_to_emit = Vec::new();
        let mut disconnected_without_check = Vec::new();

        for local_tid in affected_threads {
            self.clear_child_turn_activity(&local_tid);
            let settled_ids =
                self.settle_thread_pending_interactions(&local_tid, "已随进程断开结清", now);
            self.settle_running_tools_for_thread(&local_tid, now);
            let turn_opt = remaining_turns.get(&local_tid);
            let metrics = turn_opt
                .map(|t| t.turn_metrics.clone())
                .or_else(|| {
                    self.db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|t| t.turn_metrics)
                })
                .unwrap_or_else(TurnMetrics::empty);
            let _ = self.db.update_thread_state_and_metrics(
                &local_tid,
                &ThreadRunState::Idle,
                &metrics,
                now,
            );
            self.emit(CoreEvent::ThreadStateUpdated {
                thread_id: local_tid.clone(),
                state: ThreadRunState::Idle,
                turn_metrics: metrics,
            });
            let settled_note = if settled_ids.is_empty() {
                String::new()
            } else {
                format!("，已自动结清 {} 项挂起交互", settled_ids.len())
            };

            // M1-09 / V3-14: record an in-flight turn (text and/or image-only) for `thread/read`
            // native reconciliation instead of blindly auto-resending after abnormal disconnect.
            if let Some(turn) = turn_opt
                && !turn.native_thread_id.trim().is_empty()
                && (!turn.prompt_text.trim().is_empty() || !turn.image_sha256s.is_empty())
            {
                let check = PendingDisconnectCheck {
                    thread_id: local_tid.clone(),
                    native_session_id: turn.native_thread_id.clone(),
                    prompt_text: turn.prompt_text.clone(),
                    image_sha256s: turn.image_sha256s.clone(),
                    images: turn.images.clone(),
                    expected_turn_id: (!turn.turn_id.trim().is_empty())
                        .then(|| turn.turn_id.clone()),
                    prior_turn_id: self.last_completed_turn_ids.get(&local_tid).cloned(),
                    model_id: turn.model_id.clone(),
                    thinking_level: turn.thinking_level,
                    disconnect_reason: full_reason.clone(),
                };
                self.pending_disconnect_checks
                    .insert(local_tid.clone(), check.clone());
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "codex.disconnect.check_pending",
                    &serde_json::json!({
                        "native_session_id": check.native_session_id,
                        "expected_turn_id": check.expected_turn_id,
                        "reason": full_reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "codex-disconnected",
                    format!(
                        "Codex 连接已关闭：{full_reason}{settled_note}。未自动重发本次回合，请点击「核对并恢复」查询原生记录确认状态。"
                    ),
                    now,
                );
                pending_checks_to_emit.push(check);
            } else {
                self.persist_and_emit_notice(
                    &local_tid,
                    "codex-disconnected",
                    format!("Codex 连接已关闭：{full_reason}{settled_note}"),
                    now,
                );
                disconnected_without_check.push(local_tid);
            }
        }
        if role == CodexClientRole::ReadOnlyReview {
            self.shutdown_codex_review();
        } else {
            self.shutdown_codex();
        }
        // WO-160 (P1-07): Exit `auto_compacting` and resume queued mailbox & watch delivery for
        // any thread that was awaiting Codex compaction on the disconnected client role.
        for tid in disconnected_compacting_threads {
            self.on_long_session_compaction_finished(&tid, false, now);
            self.drain_thread_mailbox_on_idle(&tid, now);
            self.drain_pending_watches_for_parent(&tid, now);
        }
        let mut watched_checks_to_reconcile: Vec<(String, String)> = Vec::new();
        for check in pending_checks_to_emit {
            let prompt_text = check.display_prompt();
            if self.has_any_target_watch(&check.thread_id) {
                watched_checks_to_reconcile
                    .push((check.thread_id.clone(), check.disconnect_reason.clone()));
            }
            self.emit(CoreEvent::DisconnectCheckPending {
                thread_id: check.thread_id,
                native_session_id: check.native_session_id,
                prompt_text,
                expected_turn_id: check.expected_turn_id,
                reason: check.disconnect_reason,
            });
        }
        // WO-B: Settle watches immediately for threads that disconnected without a reconcilable
        // native turn, and run read-only `thread/read` reconciliation for watched threads that do.
        for tid in disconnected_without_check {
            self.record_delegation_terminal_for_child(
                &tid,
                DelegationPhase::Failed,
                Some(&full_reason),
                now,
            );
            self.settle_target_watches_unconditionally(
                &tid,
                WatchTerminalOutcome::Interrupted,
                Some(&full_reason),
                now,
            );
        }
        for (tid, disconnect_reason) in watched_checks_to_reconcile {
            self.reconcile_codex_disconnect_for_watched_thread(&tid, &disconnect_reason, now);
        }
        self.sample_and_emit_memory();
        self.emit_reclaim_report(
            ReclaimPhase::Idle,
            Vec::new(),
            "Codex 进程已退出".to_string(),
        );
    }

    fn reconcile_codex_disconnect_for_watched_thread(
        &mut self,
        thread_id: &str,
        disconnect_reason: &str,
        now: i64,
    ) {
        let client_role = self.codex_role_for_thread(thread_id);
        let ready_for_read = self.has_codex_factory_for_role(client_role)
            && (client_role == CodexClientRole::ReadOnlyReview
                || !self.codex_lifecycle.is_reclaiming());
        if ready_for_read {
            self.handle_check_disconnect_recovery(thread_id.to_string(), now);
        }
        // If read-only reconciliation could not settle the watch (e.g. Codex failed to respawn,
        // or native history did not contain the turn), settle as Interrupted without resending.
        if self.has_any_target_watch(thread_id) {
            let reason = if self.pending_disconnect_retries.contains_key(thread_id) {
                format!(
                    "Codex 进程断开，只读核对原生记录未查到该回合（未自动重发）：{disconnect_reason}"
                )
            } else {
                format!("Codex 进程断开，无法确认原生终态（未自动重发）：{disconnect_reason}")
            };
            self.record_delegation_terminal_for_child(
                thread_id,
                DelegationPhase::Failed,
                Some(&reason),
                now,
            );
            self.settle_target_watches_unconditionally(
                thread_id,
                WatchTerminalOutcome::Interrupted,
                Some(&reason),
                now,
            );
        }
    }

    pub(super) fn handle_check_disconnect_recovery(&mut self, thread_id: String, now: i64) {
        let Some(check) = self.pending_disconnect_checks.get(&thread_id).cloned() else {
            return;
        };
        if let Ok(Some(meta)) = self.db.get_thread_metadata(&thread_id, now)
            && meta.harness != HarnessKind::Codex
        {
            if let Some(unk_rec) = self
                .context_runtime
                .pending_unknown_receipts
                .get(&thread_id)
                .cloned()
                && self.reconcile_non_codex_unknown_receipt_from_native_files(
                    &meta,
                    &unk_rec,
                    &check.prompt_text,
                    now,
                )
            {
                return;
            }
            self.emit(CoreEvent::Error {
                operation: "CheckDisconnectRecovery".into(),
                message: "原生记录中暂未查到受理证据；请确认结果后手动选择重试或放弃（已禁止自动重发）"
                    .to_string(),
            });
            return;
        }
        let client_role = match self.try_codex_role_for_thread(&thread_id) {
            Ok(role) => role,
            Err(reason) => {
                self.emit(CoreEvent::Error {
                    operation: "CheckDisconnectRecovery".into(),
                    message: reason,
                });
                return;
            }
        };
        if client_role == CodexClientRole::Standard && self.codex_lifecycle.is_reclaiming() {
            self.emit(CoreEvent::Error {
                operation: "CheckDisconnectRecovery".into(),
                message: "Codex 空闲回收正在进行中，请等待旧进程完全退出后再核对原生记录"
                    .to_string(),
            });
            return;
        }

        let read_res = self
            .ensure_codex_client_for_role(client_role)
            .and_then(|client| client.thread_read(&check.native_session_id, true));

        let raw_thread = match read_res {
            Ok(val) => val,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: "CheckDisconnectRecovery".into(),
                    message: format!(
                        "查询 Codex 原生记录失败：{}",
                        clean_diagnostic(&err.message)
                    ),
                });
                return;
            }
        };

        let native_turns = parse_codex_thread_read_turns(&raw_thread);
        let outcome = if let Some(unk_rec) = self
            .context_runtime
            .pending_unknown_receipts
            .get(&thread_id)
        {
            // WO-160 (R2-P1-04): When reconciling a persisted `unknown` receipt, strictly match
            // ONLY by confirmed native `turn_id` (`expected_turn_id` / `request_ref`) or the
            // unique `receipt_id` embedded in the wire envelope — NEVER fall back to plain
            // user-text equality (which would misidentify an earlier completed same-text turn
            // such as "继续" as the current post-crash attempt).
            let receipt_needle = format!("receipt={}", unk_rec.receipt_id);
            let expected_turn_id = check
                .expected_turn_id
                .as_deref()
                .or(unk_rec.request_ref.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let matched_unknown = native_turns.iter().rev().find(|turn| {
                let is_prior = check
                    .prior_turn_id
                    .as_deref()
                    .is_some_and(|prior| prior == turn.turn_id);
                if is_prior {
                    return false;
                }
                if let Some(exp_tid) = expected_turn_id
                    && turn.turn_id == exp_tid
                {
                    return true;
                }
                turn.user_prompt_texts.iter().any(|txt| {
                    txt.contains(&receipt_needle) || txt.contains(&unk_rec.receipt_id)
                })
            });
            if let Some(turn) = matched_unknown {
                DisconnectReconcileOutcome::AlreadyAccepted {
                    matched_turn_id: turn.turn_id.clone(),
                    turn_status: turn.status,
                    missing_items: turn.syncable_transcript_items(),
                    duration_ms: turn.duration_ms,
                    error_message: turn.error_message.as_deref().map(clean_diagnostic),
                }
            } else {
                DisconnectReconcileOutcome::NotFound {
                    reason: format!(
                        "Codex 原生记录中未找到与未确认回执（receipt={}）匹配的原生 turn_id 或回执标识；已禁止凭同文历史回合确认成功，请手动核对后重试或放弃",
                        unk_rec.receipt_id
                    ),
                }
            }
        } else {
            reconcile_disconnect_against_native_turns(&check, &native_turns)
        };
        match outcome {
            DisconnectReconcileOutcome::AlreadyAccepted {
                matched_turn_id,
                turn_status,
                missing_items,
                duration_ms,
                error_message,
            } => {
                self.pending_disconnect_checks.remove(&thread_id);
                self.pending_disconnect_retries.remove(&thread_id);
                let _ = self.reconcile_pending_unknown_receipt_for_thread(&thread_id, true, now);
                self.last_completed_turn_ids
                    .insert(thread_id.clone(), matched_turn_id.clone());

                let mut synced_count = 0usize;
                for item in missing_items {
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&thread_id, &item, now)
                    {
                        synced_count += 1;
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: thread_id.clone(),
                            item: seq_item,
                        });
                    }
                }

                let mut metrics = self
                    .db
                    .get_thread_metadata(&thread_id, now)
                    .ok()
                    .flatten()
                    .map(|m| m.turn_metrics)
                    .unwrap_or_else(TurnMetrics::empty);
                if let Some(ms) = duration_ms {
                    metrics.elapsed_secs = Some(ms.div_ceil(1000));
                }
                let final_state = match turn_status {
                    CodexTurnStatus::Completed => ThreadRunState::Completed,
                    _ => ThreadRunState::Idle,
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread_id, &final_state, &metrics, now);
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread_id.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                let mut notice_text = if synced_count > 0 {
                    format!(
                        "原生记录已受理本次回合，已跳过重复发送（已同步 {synced_count} 条缺失结果）。"
                    )
                } else {
                    "原生记录已受理本次回合，已跳过重复发送。".to_string()
                };
                let cleaned_err = error_message
                    .as_deref()
                    .map(clean_diagnostic)
                    .filter(|m| !m.trim().is_empty());
                if let Some(ref err_msg) = cleaned_err {
                    notice_text.push_str(&format!("（原生回合状态异常：{err_msg}）"));
                }
                let _ = self.db.append_journal_event(
                    Some(&thread_id),
                    "codex.disconnect.reconciled",
                    &serde_json::json!({
                        "matched_turn_id": matched_turn_id,
                        "synced_items": synced_count,
                        "accepted_by_native": true,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread_id,
                    "codex-recovery-accepted",
                    notice_text.clone(),
                    now,
                );
                self.emit(CoreEvent::DisconnectRecoveryResolved {
                    thread_id: thread_id.clone(),
                    accepted_by_native: true,
                    message: notice_text,
                });

                // WO-B / WO-160: Reconcile linked delegation (including UnknownDispatch) from
                // native evidence and settle any armed watches & running scheduled runs.
                let conn_gen = self
                    .codex_client_for_role(client_role)
                    .map(CodexClient::connection_generation);
                let evidence = NativeAcceptanceEvidence::Codex {
                    native_thread_id: check.native_session_id.clone(),
                    turn_id: matched_turn_id.clone(),
                    connection_generation: conn_gen,
                };
                let (del_phase, watch_outcome, watch_reason): (
                    DelegationPhase,
                    WatchTerminalOutcome,
                    Option<String>,
                ) = match turn_status {
                    CodexTurnStatus::Completed => {
                        (DelegationPhase::Succeeded, WatchTerminalOutcome::Succeeded, None)
                    }
                    CodexTurnStatus::Failed => (
                        DelegationPhase::Failed,
                        WatchTerminalOutcome::Failed,
                        Some(
                            cleaned_err
                                .clone()
                                .unwrap_or_else(|| "Codex 原生回合执行失败".to_string()),
                        ),
                    ),
                    CodexTurnStatus::Interrupted => (
                        DelegationPhase::Cancelled,
                        WatchTerminalOutcome::Cancelled,
                        Some(
                            cleaned_err
                                .clone()
                                .unwrap_or_else(|| "Codex 原生回合已中断".to_string()),
                        ),
                    ),
                    CodexTurnStatus::InProgress => (
                        DelegationPhase::Failed,
                        WatchTerminalOutcome::Interrupted,
                        Some(format!(
                            "Codex 断连恢复核对显示原生回合未完成：{}",
                            check.disconnect_reason
                        )),
                    ),
                };
                self.reconcile_delegation_terminal_from_native_evidence(
                    &thread_id,
                    evidence,
                    del_phase,
                    watch_reason.as_deref(),
                    now,
                );
                self.on_target_thread_terminal(
                    &thread_id,
                    watch_outcome,
                    watch_reason.as_deref(),
                    now,
                );
            }
            DisconnectReconcileOutcome::NotFound { reason } => {
                self.pending_disconnect_checks.remove(&thread_id);
                let had_startup_unknown =
                    self.reconcile_pending_unknown_receipt_for_thread(&thread_id, false, now);
                let prompt_text = check.display_prompt();
                self.pending_disconnect_retries
                    .insert(thread_id.clone(), check);
                let _ = self.db.append_journal_event(
                    Some(&thread_id),
                    "codex.disconnect.retry_prompted",
                    &serde_json::json!({
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &thread_id,
                    "codex-recovery-not-found",
                    format!("核对原生记录未查到本次回合：{reason}。请确认是否重试发送或放弃。"),
                    now,
                );
                self.emit(CoreEvent::DisconnectRetryPrompt {
                    thread_id: thread_id.clone(),
                    prompt_text,
                    reason: reason.clone(),
                });
                if had_startup_unknown {
                    // Settle startup-recovered unknown delegation / watch / schedule without
                    // automatic resend or fallback (`WO-160` P1-03).
                    self.mark_scheduled_run_unknown_acceptance(&thread_id);
                    self.record_delegation_terminal_for_child(
                        &thread_id,
                        DelegationPhase::Failed,
                        Some(&reason),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &thread_id,
                        WatchTerminalOutcome::Interrupted,
                        Some(&reason),
                        now,
                    );
                }
            }
        }
    }

    pub(super) fn handle_confirm_disconnect_retry(&mut self, thread_id: String, now: i64) {
        let Some(check) = self
            .pending_disconnect_retries
            .remove(&thread_id)
            .or_else(|| self.pending_disconnect_checks.remove(&thread_id))
        else {
            return;
        };
        let _ = self.reconcile_pending_unknown_receipt_for_thread(&thread_id, false, now);
        let Some(thread) = self
            .db
            .get_thread_metadata(&thread_id, now)
            .ok()
            .flatten()
        else {
            self.emit(CoreEvent::Error {
                operation: "ConfirmDisconnectRetry".into(),
                message: format!("thread '{thread_id}' not found"),
            });
            return;
        };

        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id: thread_id.clone(),
            accepted_by_native: false,
            message: "用户已确认重试发送".to_string(),
        });
        self.persist_and_emit_notice(
            &thread_id,
            "codex-recovery-retry",
            "已按用户确认重试发送断连前的未受理消息…".to_string(),
            now,
        );

        let retry_prompt = check.display_prompt();
        match thread.harness {
            HarnessKind::Pi => {
                self.dispatch_pi_prompt(
                    &thread,
                    &retry_prompt,
                    check.images,
                    check.model_id,
                    check.thinking_level,
                    Instant::now(),
                    None,
                );
                return;
            }
            HarnessKind::Agy
            | HarnessKind::OpenCode
            | HarnessKind::QwenCode
            | HarnessKind::Kilo
            | HarnessKind::Omp
            | HarnessKind::Cline => {
                self.dispatch_agy_prompt(
                    &thread,
                    &retry_prompt,
                    check.images,
                    check.model_id,
                    check.thinking_level,
                    Instant::now(),
                    None,
                );
                return;
            }
            HarnessKind::Codex => {}
        }

        let queued_prompt = QueuedCodexPrompt {
            prediction: None,
            thread: thread.clone(),
            content: retry_prompt,
            images: check.images,
            model_id: check.model_id,
            thinking_level: check.thinking_level,
            submitted_at: Instant::now(),
        };
        match self.codex_lifecycle.enqueue_prompt(queued_prompt) {
            PromptEnqueueAction::DispatchNow(prompt) => {
                self.dispatch_codex_prompt(
                    &prompt.thread,
                    &prompt.content,
                    prompt.images,
                    prompt.model_id,
                    prompt.thinking_level,
                    prompt.submitted_at,
                    prompt.prediction,
                );
            }
            PromptEnqueueAction::QueuedDuringReclaim { queue_len } => {
                let waiting_state = ThreadRunState::Running {
                    action_summary: "等待空闲进程回收完成，即将重试发送…".to_string(),
                };
                let metrics = thread.turn_metrics.clone();
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &waiting_state,
                    &metrics,
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id,
                    state: waiting_state,
                    turn_metrics: metrics,
                });
                self.emit_reclaim_report(
                    ReclaimPhase::Reclaiming,
                    Vec::new(),
                    format!("回收中已暂存 {queue_len} 条消息，待旧进程归零后恢复并发送…"),
                );
            }
        }
    }

    pub(super) fn handle_dismiss_disconnect_retry(&mut self, thread_id: String, now: i64) {
        let had_pending = self.pending_disconnect_checks.remove(&thread_id).is_some()
            | self.pending_disconnect_retries.remove(&thread_id).is_some()
            | self.reconcile_pending_unknown_receipt_for_thread(&thread_id, false, now);
        if !had_pending {
            return;
        }
        self.persist_and_emit_notice(
            &thread_id,
            "codex-recovery-dismissed",
            "已放弃重试发送断连前的未确认消息。".to_string(),
            now,
        );
        self.emit(CoreEvent::DisconnectRecoveryResolved {
            thread_id: thread_id.clone(),
            accepted_by_native: false,
            message: "已放弃重试发送".to_string(),
        });
        self.mark_scheduled_run_unknown_acceptance(&thread_id);
        self.record_delegation_terminal_for_child(
            &thread_id,
            DelegationPhase::Cancelled,
            Some("已放弃断连重试"),
            now,
        );
        self.settle_target_watches_unconditionally(
            &thread_id,
            WatchTerminalOutcome::Interrupted,
            Some("断连后已放弃重试"),
            now,
        );
        self.settle_scheduled_task_run_for_thread(
            &thread_id,
            WatchTerminalOutcome::Cancelled,
            Some("已放弃断连重试"),
            now,
        );
    }

    /// Best-effort stops in-flight Codex work for `local_tid`, cleans local runtime trackers,
    /// and invokes native `thread/archive` when a Codex client is active (`WO-007`).
    ///
    /// Never blocks or fails local archiving; returns `true` when the native `thread/archive` RPC succeeded.
    pub(super) fn best_effort_codex_archive_thread(
        &mut self,
        local_tid: &str,
        native_sid: Option<&str>,
        now: i64,
    ) -> bool {
        let _ = self.pending_turn_launches.cancel(local_tid);
        let active_turn = self.active_turns.remove(local_tid);
        self.clear_child_turn_activity(local_tid);
        if let Some(ref turn) = active_turn {
            if !turn.turn_id.trim().is_empty() {
                self.cancelled_codex_turns
                    .entry(local_tid.to_string())
                    .or_default()
                    .insert(turn.turn_id.clone());
            } else {
                *self
                    .codex_cancelled_unconfirmed_launches
                    .entry(local_tid.to_string())
                    .or_insert(0) += 1;
            }
        }
        let _ = self
            .codex_lifecycle
            .remove_queued_prompts(|p| p.thread.id == local_tid);
        let _ = self.shared.remove_deferred_codex_prompts(local_tid);
        let role = self
            .context_runtime
            .active_turn_roles
            .remove(local_tid)
            .unwrap_or_else(|| self.codex_role_for_thread(local_tid));
        let pending_ids: Vec<String> = self
            .pending_server_requests
            .iter()
            .filter(|(_, p)| p.local_thread_id == local_tid)
            .map(|(iid, _)| iid.clone())
            .collect();
        for interaction_id in pending_ids {
            let req_role = self
                .context_runtime
                .pending_server_request_roles
                .remove(&interaction_id)
                .unwrap_or(role);
            if let Some(pending) = self.pending_server_requests.remove(&interaction_id)
                && let Some(client) = self.codex_client_for_role(req_role)
            {
                let _ = client.reply_server_request(
                    &pending.request_key,
                    pending.request.build_cancel_response("会话已归档，待确认项已自动结清"),
                );
            }
        }
        if let Some(ref turn) = active_turn
            && !turn.turn_id.trim().is_empty()
            && let Some(client) = self.codex_client_for_role(role)
        {
            // Archiving ignores the interrupt result. Preserve wire order without
            // waiting for a reply before submitting the archive request.
            let _ = client.enqueue_interrupt(&turn.native_thread_id, &turn.turn_id);
        }
        self.interrupting_turns.remove(local_tid);
        self.compacting_threads.remove(local_tid);
        self.active_background_tasks.remove(local_tid);
        self.pending_disconnect_checks.remove(local_tid);
        self.pending_disconnect_retries.remove(local_tid);
        self.codex_hosted_threads.remove(local_tid);

        let clean_native = native_sid.map(str::trim).filter(|s| !s.is_empty());
        if let Some(sid) = clean_native {
            self.attached_native_threads.remove(sid);
            self.context_runtime.attached_native_thread_meta.remove(sid);
            self.native_to_local_thread.remove(sid);
        }

        let Some(sid) = clean_native else {
            return false;
        };
        let Some(client) = self.codex_client_for_role(role) else {
            return false;
        };
        match client.thread_archive(sid) {
            Ok(_) => {
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "codex.thread.archived",
                    &serde_json::json!({ "native_session_id": sid, "synced": true }).to_string(),
                    now,
                );
                true
            }
            Err(err) => {
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "codex.thread.archive_failed",
                    &serde_json::json!({
                        "native_session_id": sid,
                        "synced": false,
                        "error": clean_diagnostic(&err.message),
                    })
                    .to_string(),
                    now,
                );
                false
            }
        }
    }

    /// Best-effort invokes Codex native `thread/unarchive` routed by thread client role (`WO-007`, `WO-160`).
    pub(super) fn best_effort_codex_unarchive_thread(
        &self,
        local_tid: &str,
        native_sid: Option<&str>,
    ) -> bool {
        let Some(sid) = native_sid.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let role = self.codex_role_for_thread(local_tid);
        let Some(client) = self.codex_client_for_role(role) else {
            return false;
        };
        client.thread_unarchive(sid).is_ok()
    }

    /// Gracefully detaches a single Codex thread's native session mappings for seamless native
    /// session relay (`WO-126`) without affecting the shared `CodexClient` or any other thread.
    pub(super) fn detach_codex_session_for_relay(
        &mut self,
        local_tid: &str,
        native_sid: Option<&str>,
        now: i64,
    ) {
        self.codex_hosted_threads.remove(local_tid);
        self.compacting_threads.remove(local_tid);
        self.interrupting_turns.remove(local_tid);
        self.active_background_tasks.remove(local_tid);
        self.pending_disconnect_checks.remove(local_tid);
        self.pending_disconnect_retries.remove(local_tid);
        self.last_completed_turn_ids.remove(local_tid);
        self.codex_last_billed_totals.remove(local_tid);

        let mut detached_sids: Vec<String> = self
            .native_to_local_thread
            .iter()
            .filter(|(_, tid)| tid.as_str() == local_tid)
            .map(|(sid, _)| sid.clone())
            .collect();
        if let Some(sid) = native_sid.map(str::trim).filter(|s| !s.is_empty())
            && !detached_sids.iter().any(|existing| existing == sid)
        {
            detached_sids.push(sid.to_string());
        }
        for sid in &detached_sids {
            self.attached_native_threads.remove(sid);
            self.native_to_local_thread.remove(sid);
        }
        if !detached_sids.is_empty() {
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "codex.thread.seamless_relay_detached",
                &serde_json::json!({ "detached_native_session_ids": detached_sids }).to_string(),
                now,
            );
        }
    }

    /// Best-effort invokes Codex native `thread/name/set` routed by thread client role (`WO-007`, `WO-160`).
    pub(super) fn best_effort_codex_rename_thread(
        &self,
        local_tid: &str,
        native_sid: Option<&str>,
        title: &str,
    ) -> bool {
        let Some(sid) = native_sid.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        let role = self.codex_role_for_thread(local_tid);
        let Some(client) = self.codex_client_for_role(role) else {
            return false;
        };
        client.thread_name_set(sid, title).is_ok()
    }
}
