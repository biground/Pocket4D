//! Core worker main event loop, timer ticks, telemetry sampling, and async result dispatch.

use super::*;

impl CoreWorker {
    pub(super) fn sample_and_emit_memory(&mut self) {
        use crate::process::memory::{EngineJobGroup, ProcessBucket};

        let mut groups: Vec<EngineJobGroup> = Vec::new();
        if let Some(client) = self.codex_client.as_ref() {
            match client.alive_pids() {
                Ok(alive) => {
                    groups.push(EngineJobGroup {
                        engine: ProcessBucket::Codex,
                        root_pid: client.root_pid(),
                        job_pids: alive,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        for pi_client in self.pi_clients.values() {
            match pi_client.alive_pids_result() {
                Ok(alive) => {
                    groups.push(EngineJobGroup {
                        engine: ProcessBucket::Pi,
                        root_pid: pi_client.root_pid(),
                        job_pids: alive,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 Pi Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        for agy_client in self.agy_clients.values() {
            let bucket = match agy_client.harness() {
                HarnessKind::OpenCode => ProcessBucket::OpenCode,
                HarnessKind::QwenCode => ProcessBucket::QwenCode,
                HarnessKind::Kilo => ProcessBucket::Kilo,
                HarnessKind::Omp => ProcessBucket::Omp,
                HarnessKind::Cline => ProcessBucket::Cline,
                _ => ProcessBucket::Agy,
            };
            let label = agy_client.harness().label();
            match agy_client.alive_pids() {
                Ok(alive) => {
                    groups.push(EngineJobGroup {
                        engine: bucket,
                        root_pid: agy_client.root_pid(),
                        job_pids: alive,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: "SampleMemoryTelemetry".into(),
                        message: format!("查询 {label} Job Object 存活子进程失败：{}", err.message),
                    });
                    return;
                }
            }
        }
        if let Ok((telemetry, breakdown)) = self.memory_sampler.sample_engines(&groups) {
            self.last_memory_sample_at = Instant::now();
            self.shared.set_latest_memory_breakdown(breakdown);
            self.emit(CoreEvent::MemoryTelemetryUpdated(telemetry));
        }
    }

    pub(super) fn current_codex_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        match self.codex_client.as_ref() {
            Some(client) => client.alive_pids().map(|pids| pids.len()),
            None => Ok(0),
        }
    }

    pub(super) fn current_pi_alive_child_count(&self) -> Result<usize, crate::process::JobError> {
        let mut pids = HashSet::new();
        for client in self.pi_clients.values() {
            for pid in client.alive_pids_result()? {
                pids.insert(pid);
            }
        }
        Ok(pids.len())
    }

    pub(super) fn current_acp_alive_child_count(
        &self,
        harness: HarnessKind,
    ) -> Result<usize, crate::process::JobError> {
        let mut pids = HashSet::new();
        for client in self.agy_clients.values() {
            if client.harness() != harness {
                continue;
            }
            for pid in client.alive_pids()? {
                pids.insert(pid);
            }
        }
        Ok(pids.len())
    }

    pub(super) fn total_pi_queued_prompts(&self) -> usize {
        self.pi_lifecycles
            .values()
            .map(ProcessLifecycleQueue::queued_prompt_count)
            .sum()
    }

    pub(super) fn total_acp_queued_prompts(&self, harness: HarnessKind) -> usize {
        self.agy_lifecycles
            .iter()
            .filter(|(tid, _)| {
                self.agy_clients
                    .get(*tid)
                    .map(AgyClient::harness)
                    .unwrap_or_else(|| self.acp_harness_for_thread(tid, unix_epoch_ms()))
                    == harness
            })
            .map(|(_, q)| q.queued_prompt_count())
            .sum()
    }

    pub(super) fn total_agy_queued_prompts(&self) -> usize {
        self.total_acp_queued_prompts(HarnessKind::Agy)
    }

    pub(super) fn tick_timers(&mut self) {
        let now = unix_epoch_ms();
        let mut metrics_updates = Vec::new();
        for (local_tid, turn) in &mut self.active_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (local_tid, turn) in &mut self.active_pi_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (local_tid, turn) in &mut self.active_agy_turns {
            let elapsed = turn.started_at.elapsed().as_secs();
            if elapsed > turn.last_elapsed_secs {
                turn.last_elapsed_secs = elapsed;
                turn.turn_metrics.elapsed_secs = Some(elapsed);
                metrics_updates.push((local_tid.clone(), turn.turn_metrics.clone()));
            }
        }
        for (tid, metrics) in metrics_updates {
            let _ = self.db.update_thread_turn_metrics(&tid, &metrics, now);
            self.emit(CoreEvent::TurnMetricsUpdated {
                thread_id: tid,
                turn_metrics: metrics,
            });
        }

        self.poll_codex_interrupts(now);
        self.poll_timed_out_codex_compactions(now);
        self.prune_expired_remote_acp_steer_replies();
        self.tick_agy_background_and_wake_observers(now);
        self.check_quota_recovery_banners(now);
        self.drain_all_pending_watches(now);
        self.tick_thread_timers(now);
        self.drain_all_pending_stall_notices(now);
        self.check_stalled_child_threads(now);
        self.check_pi_auto_idle_reclaim(now);
        self.check_agy_auto_idle_reclaim(now);

        if (self.codex_client.is_some()
            || !self.pi_clients.is_empty()
            || !self.agy_clients.is_empty())
            && self.last_memory_sample_at.elapsed() >= ACTIVE_MEMORY_POLL_INTERVAL
        {
            self.sample_and_emit_memory();
        }
    }

    pub(super) fn handle_worker_async_result(&mut self, result: WorkerAsyncResult, now: i64) {
        self.prune_finished_dispatch_workers();

        match result {
            WorkerAsyncResult::CodexThreadPrepared {
                client_role,
                prediction,
                thread,
                content,
                images,
                effective_model,
                effective_thinking,
                effort,
                cwd,
                launch,
                result,
            } => {
                let live_generation = self.live_generation_for_role(client_role);
                if !self
                    .pending_turn_launches
                    .is_current(&thread.id, launch, live_generation)
                {
                    // Stale callback from a cancelled launch or superseded Codex process generation.
                    return;
                }
                match result {
                    Ok(prepared) => {
                        // WO-160 (R3-P0-01): Mandatory fail-closed read-only verification gate
                        // BEFORE `spawn_codex_turn_start`! Never uses `reported_permission_mode`
                        // fallback — requires raw `sandbox ∈ {readOnly, read-only} && approvalPolicy == never`.
                        if client_role == CodexClientRole::ReadOnlyReview {
                            if !prepared.reported_permissions.is_strict_read_only() {
                                if let Some(client) = self.codex_client_for_role(client_role) {
                                    let _ = client.thread_archive(&prepared.native_tid);
                                }
                                self.attached_native_threads.remove(&prepared.native_tid);
                                self.context_runtime
                                    .attached_native_thread_meta
                                    .remove(&prepared.native_tid);
                                self.pending_turn_launches
                                    .complete(&thread.id, launch, live_generation);
                                let reason = format!(
                                    "readonly_isolation_unverified: Codex thread/start 未确认强只读策略（sandbox={:?}, approvalPolicy={:?}），已拒绝发送 turn/start",
                                    prepared.reported_permissions.sandbox,
                                    prepared.reported_permissions.approval_policy
                                );
                                let _ = self
                                    .db
                                    .finalize_pending_verification_unchecked_for_review_thread(
                                        &thread.id, &reason, now,
                                    );
                                self.finalize_local_preflight_failure(
                                    &thread,
                                    None,
                                    "CodexSubmitPrompt",
                                    &reason,
                                    true,
                                    now,
                                );
                                return;
                            }
                            self.context_runtime
                                .verified_strict_readonly_threads
                                .insert((prepared.native_tid.clone(), live_generation));
                            let live_model = prepared
                                .reported_model
                                .as_deref()
                                .or(effective_model.as_deref());
                            if let Some(del_id) = self.resolve_active_delegation_id(&thread.id) {
                                let _ = set_delegation_read_only_enforced(
                                    &mut self.db,
                                    &del_id,
                                    true,
                                    live_model,
                                    now,
                                );
                            }
                            if let Some(m) = live_model {
                                let _ = self.db.record_verification_actual_review_model(
                                    &thread.id, m, now,
                                );
                            }
                        }

                        // R4-P1-01: Re-check whether the project was deleted / native prefix was
                        // invalidated while `thread/start` or `thread/resume` was in flight!
                        let prefix_invalidated = self
                            .db
                            .get_thread_context_state(&thread.id)
                            .ok()
                            .flatten()
                            .and_then(|st| st.native_prefix_invalidated_reason)
                            .is_some();
                        if prefix_invalidated {
                            if let Some(client) = self.codex_client_for_role(client_role) {
                                let _ = client.thread_archive(&prepared.native_tid);
                            }
                            self.attached_native_threads.remove(&prepared.native_tid);
                            self.context_runtime
                                .attached_native_thread_meta
                                .remove(&prepared.native_tid);
                            let _ = self.db.clear_thread_native_session_for_relay(&thread.id, now);
                            let _ = self.db.advance_thread_native_epoch_for_relay(&thread.id, None, now);
                            self.pending_turn_launches
                                .complete(&thread.id, launch, live_generation);
                            let mut fresh_thread = thread.clone();
                            fresh_thread.native_session_id = None;
                            if let Ok(Some(meta)) = self.db.get_thread_metadata(&thread.id, now) {
                                fresh_thread = meta;
                            }
                            self.dispatch_codex_prompt(
                                &fresh_thread,
                                &content,
                                images,
                                effective_model,
                                effective_thinking,
                                Instant::now(),
                                prediction,
                            );
                            return;
                        }
                        if prepared.newly_started {
                            let _ = self.db.update_thread_native_session(
                                &thread.id,
                                Some(&prepared.native_tid),
                                now,
                            );
                            if client_role == CodexClientRole::Standard {
                                let _ = self.db.record_codex_context_tool_sid(
                                    &thread.id,
                                    &prepared.native_tid,
                                    now,
                                );
                            }
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.thread.started",
                                &serde_json::json!({
                                    "native_session_id": prepared.native_tid,
                                    "reported_permission_mode": prepared.reported_permission_mode,
                                    "client_role": client_role.code(),
                                })
                                .to_string(),
                                now,
                            );
                            self.emit(CoreEvent::NativeSessionUpdated {
                                thread_id: thread.id.clone(),
                                native_session_id: Some(prepared.native_tid.clone()),
                            });
                        }
                        self.attached_native_threads
                            .insert(prepared.native_tid.clone());
                        self.context_runtime
                            .attached_native_thread_meta
                            .insert(prepared.native_tid.clone(), (client_role, live_generation));
                        if let Some((resumed_id, latency_ms)) = prepared.cold_resume_info {
                            self.last_resume_latency_ms = Some(latency_ms);
                            self.last_resumed_session_id = Some(resumed_id.clone());
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.thread.resumed",
                                &serde_json::json!({
                                    "native_session_id": resumed_id,
                                    "resume_latency_ms": latency_ms,
                                    "reported_permission_mode": prepared.reported_permission_mode,
                                    "client_role": client_role.code(),
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_reclaim_report(
                                ReclaimPhase::Idle,
                                Vec::new(),
                                format!("已恢复原会话（冷续耗时 {latency_ms} ms）"),
                            );
                        }
                        let Some(rpc) = self
                            .codex_client_for_role(client_role)
                            .and_then(|c| c.rpc_handle().ok())
                            .filter(|r| r.connection_generation() == launch.connection_generation)
                        else {
                            self.pending_turn_launches
                                .complete(&thread.id, launch, live_generation);
                            self.handle_codex_dispatch_error(
                                &thread,
                                &content,
                                &images,
                                effective_model,
                                effective_thinking,
                                Some(prepared.native_tid),
                                false,
                                HarnessError::new("codex stdio client is shut down"),
                                now,
                            );
                            return;
                        };
                        self.spawn_codex_turn_start(
                            client_role,
                            rpc,
                            thread,
                            prepared.native_tid,
                            content,
                            images,
                            effective_model,
                            effective_thinking,
                            effort,
                            cwd,
                            launch,
                            prediction,
                        );
                    }
                    Err(err) => {
                        self.pending_turn_launches
                            .complete(&thread.id, launch, live_generation);
                        if client_role == CodexClientRole::ReadOnlyReview {
                            let _ = self
                                .db
                                .finalize_pending_verification_unchecked_for_review_thread(
                                    &thread.id,
                                    &format!("独立只读验收线程准备失败：{}", err.message),
                                    now,
                                );
                        }
                        self.handle_codex_dispatch_error(
                            &thread,
                            &content,
                            &images,
                            effective_model,
                            effective_thinking,
                            thread.native_session_id.clone(),
                            false,
                            err,
                            now,
                        );
                    }
                }
            }
            WorkerAsyncResult::CodexTurnStarted {
                client_role,
                thread,
                native_tid,
                content,
                images,
                effective_model,
                effective_thinking,
                launch,
                result,
            } => {
                let live_generation = self.live_generation_for_role(client_role);
                if !self
                    .pending_turn_launches
                    .complete(&thread.id, launch, live_generation)
                {
                    if let Some(count) = self
                        .codex_cancelled_unconfirmed_launches
                        .get_mut(&thread.id)
                    {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.codex_cancelled_unconfirmed_launches.remove(&thread.id);
                        }
                    }
                    // Cancelled before `turn/start` replied (e.g. `StopTurn` or reconnect):
                    // record the cancelled turn_id and interrupt any orphan remote turn on the
                    // same generation without mutating any newer active turn.
                    if let Ok(turn) = result
                        && launch.connection_generation == live_generation
                    {
                        let already_completed = !turn.turn_id.trim().is_empty()
                            && self
                                .last_completed_turn_ids
                                .get(&thread.id)
                                .is_some_and(|done_id| done_id == &turn.turn_id);
                        if already_completed {
                            return;
                        }
                        if !turn.turn_id.trim().is_empty() {
                            self.cancelled_codex_turns
                                .entry(thread.id.clone())
                                .or_default()
                                .insert(turn.turn_id.clone());
                            if let Some(active) = self.active_turns.get_mut(&thread.id)
                                && active.launch_id != launch.launch_id
                                && active.turn_id == turn.turn_id
                            {
                                active.turn_id.clear();
                            }
                        }
                        if let Some(rpc) = self
                            .codex_client_for_role(client_role)
                            .and_then(|c| c.rpc_handle().ok())
                        {
                            let tid_bg = native_tid;
                            let turn_id_bg = turn.turn_id;
                            let handle = thread::Builder::new()
                                .name("codex-orphan-interrupt".to_string())
                                .spawn(move || {
                                    let _ = rpc.turn_interrupt(&tid_bg, &turn_id_bg);
                                })
                                .expect("failed to spawn codex-orphan-interrupt worker");
                            self.codex_dispatch_workers.push(handle);
                        }
                    }
                    return;
                }

                match result {
                    Ok(turn) => {
                        let accepted_turn_id = turn.turn_id.clone();
                        let emit_running = if let Some(active) = self.active_turns.get_mut(&thread.id)
                            && active.launch_id == launch.launch_id
                            && active.connection_generation == launch.connection_generation
                            && active.turn_id.is_empty()
                        {
                            active.turn_id = turn.turn_id;
                            Some((
                                ThreadRunState::Running {
                                    action_summary: active.last_action_summary.clone(),
                                },
                                active.turn_metrics.clone(),
                            ))
                        } else {
                            None
                        };
                        if !accepted_turn_id.trim().is_empty() {
                            self.record_child_turn_activity(&thread.id);
                            let acceptance = NativeAcceptanceEvidence::Codex {
                                native_thread_id: native_tid.clone(),
                                turn_id: accepted_turn_id,
                                connection_generation: Some(launch.connection_generation),
                            };
                            self.complete_in_flight_watch_wake_delivered(
                                &thread.id,
                                &acceptance,
                                now,
                            );
                            self.record_delegation_accepted_for_child(
                                &thread.id,
                                acceptance,
                                now,
                            );
                        }
                        if let Some((running, metrics)) = emit_running {
                            let _ = self.db.update_thread_state_and_metrics(
                                &thread.id,
                                &running,
                                &metrics,
                                now,
                            );
                            self.emit(CoreEvent::ThreadStateUpdated {
                                thread_id: thread.id.clone(),
                                state: running,
                                turn_metrics: metrics,
                            });
                        }
                        self.replay_codex_launch_events(&thread.id, launch);
                    }
                    Err(err) => {
                        if self.active_turns.get(&thread.id).is_some_and(|active| {
                            active.launch_id == launch.launch_id
                                && active.connection_generation == launch.connection_generation
                        }) {
                            self.active_turns.remove(&thread.id);
                            self.clear_child_turn_activity(&thread.id);
                        }
                        self.handle_codex_dispatch_error(
                            &thread,
                            &content,
                            &images,
                            effective_model,
                            effective_thinking,
                            Some(native_tid),
                            true,
                            err,
                            now,
                        );
                    }
                }
            }
            WorkerAsyncResult::CodexTurnSteered {
                thread,
                native_tid,
                expected_turn_id,
                content,
                images,
                effective_model,
                effective_thinking,
                submitted_at,
                steer_policy,
                pending_remote_reply,
                result,
            } => {
                // B4: Never let an in-flight `turn/steer` reply resurrect or mutate a turn
                // that has already been interrupted or cancelled via `StopTurn`.
                let turn_cancelled = self.interrupting_turns.contains_key(&thread.id)
                    || self
                        .cancelled_codex_turns
                        .get(&thread.id)
                        .is_some_and(|s| s.contains(&expected_turn_id));
                match result {
                    Ok(steered) => {
                        if turn_cancelled || !self.active_turns.contains_key(&thread.id) {
                            if let Some(reply) = pending_remote_reply {
                                reply.reply_steer_failed(
                                    "Codex 活跃回合已结束或已取消，插话未生效",
                                );
                            }
                            return;
                        }
                        self.record_child_turn_activity(&thread.id);
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "codex.turn.steered",
                            &serde_json::json!({
                                "native_session_id": native_tid,
                                "expected_turn_id": expected_turn_id,
                                "turn_id": steered.turn_id,
                            })
                            .to_string(),
                            now,
                        );
                        self.update_running_action_summary(
                            &thread.id,
                            "Codex 正在处理插话指令…".to_string(),
                            now,
                        );
                        if let Some(reply) = pending_remote_reply {
                            let latest_seq = self
                                .db
                                .load_transcript_tail(&thread.id, 1)
                                .ok()
                                .and_then(|p| p.latest_seq);
                            reply.reply_steered(latest_seq);
                        }
                    }
                    Err(err) if is_codex_steer_fallback_error(&err) => {
                        let reason = clean_diagnostic(&err.message);
                        if let Some(reply) = pending_remote_reply {
                            reply.reply_steer_failed(reason.clone());
                        }
                        if turn_cancelled {
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.turn.steer_fallback_dropped_cancelled",
                                &serde_json::json!({
                                    "native_session_id": native_tid,
                                    "expected_turn_id": expected_turn_id,
                                    "reason": reason,
                                })
                                .to_string(),
                                now,
                            );
                            return;
                        }
                        // WO-211B (R2-P1-01): Explicit `RequireSteer` MUST NEVER degrade into
                        // queueing a deferred prompt or launching a fresh Codex turn when async
                        // `turn/steer` fails (`no active turn` / `expectedTurnId` / `activeTurnNotSteerable`).
                        if steer_policy == PromptSteerPolicy::RequireSteer {
                            let _ = self.db.append_journal_event(
                                Some(&thread.id),
                                "codex.turn.steer_rejected_require_steer",
                                &serde_json::json!({
                                    "native_session_id": native_tid,
                                    "expected_turn_id": expected_turn_id,
                                    "reason": reason,
                                })
                                .to_string(),
                                now,
                            );
                            self.handle_codex_steer_error(&thread, err, now);
                            return;
                        }
                        let _ = self.db.append_journal_event(
                            Some(&thread.id),
                            "codex.turn.steer_fallback",
                            &serde_json::json!({
                                "native_session_id": native_tid,
                                "expected_turn_id": expected_turn_id,
                                "reason": reason,
                            })
                            .to_string(),
                            now,
                        );
                        if self.active_turns.contains_key(&thread.id) {
                            self.shared.enqueue_deferred_codex_prompt(
                                thread.id.clone(),
                                QueuedCodexPrompt {
                                    prediction: None,
                                    thread,
                                    content,
                                    images,
                                    model_id: effective_model,
                                    thinking_level: effective_thinking,
                                    submitted_at,
                                },
                            );
                        } else {
                            let fresh_thread = self
                                .db
                                .get_thread_metadata(&thread.id, now)
                                .ok()
                                .flatten()
                                .unwrap_or(thread);
                            self.dispatch_codex_prompt(
                                &fresh_thread,
                                &content,
                                images,
                                effective_model,
                                effective_thinking,
                                submitted_at,
                                None,
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(reply) = pending_remote_reply {
                            let diag = clean_diagnostic(&err.message);
                            if is_codex_steer_timeout_unconfirmed_error(&err) {
                                reply.reply_steer_timeout_unconfirmed(format!(
                                    "Codex 插话请求已派发但等待确认超时，远端可能已受理，请核对远端对话后再决定是否重试（{diag}）"
                                ));
                            } else {
                                reply.reply_steer_failed(diag);
                            }
                        }
                        if self.active_turns.contains_key(&thread.id)
                            && !is_transport_disconnect_error(&err)
                        {
                            self.handle_codex_steer_error(&thread, err, now);
                        } else if turn_cancelled && !is_transport_disconnect_error(&err) {
                            return;
                        } else if steer_policy == PromptSteerPolicy::RequireSteer
                            && !is_transport_disconnect_error(&err)
                        {
                            self.handle_codex_steer_error(&thread, err, now);
                        } else {
                            self.handle_codex_dispatch_error(
                                &thread,
                                &content,
                                &images,
                                effective_model,
                                effective_thinking,
                                Some(native_tid),
                                true,
                                err,
                                now,
                            );
                        }
                    }
                }
            }
            WorkerAsyncResult::ReviewEndFingerprintComputed {
                verification_id,
                review_thread_id,
                expected_frozen_turn_id,
                expected_frozen_connection_gen,
                fingerprint_result,
            } => {
                match self.db.finalize_verification_with_end_fingerprint(
                    &crate::store::FinalizeVerificationParams {
                        verification_id: verification_id.clone(),
                        end_workspace_fingerprint: fingerprint_result,
                        expected_frozen_turn_id,
                        expected_frozen_connection_gen,
                    },
                    now,
                ) {
                    Ok(finalized) => {
                        if !review_thread_id.is_empty() {
                            let summary = finalized
                                .verdict_summary
                                .as_deref()
                                .unwrap_or("已完成独立只读验收终裁");
                            self.persist_and_emit_notice(
                                &review_thread_id,
                                "review-verdict-finalized",
                                format!("验收终裁 [{}]：{summary}", finalized.verdict_status),
                                now,
                            );
                        }
                    }
                    Err((_, _, msg)) => {
                        if !review_thread_id.is_empty() {
                            self.persist_and_emit_notice(
                                &review_thread_id,
                                "review-verdict-finalize-err",
                                format!("验收终裁失败（{verification_id}）：{msg}"),
                                now,
                            );
                        }
                    }
                }
            }
            WorkerAsyncResult::RemoteHostThreadsLoaded {
                host_id,
                shared_workspace_id,
                search,
                is_append,
                shared_workspaces,
                result,
            } => match result {
                Ok(resp) => {
                    let page = RemoteHostThreadsPage {
                        host_id: resp.host_id,
                        shared_workspace_id,
                        search,
                        threads: resp.threads,
                        next_cursor: resp.next_cursor,
                        has_more: resp.has_more,
                        is_append,
                        shared_workspaces,
                    };
                    self.remote_views.record_host_threads_page(page.clone());
                    self.emit(CoreEvent::RemoteHostThreadsLoaded(page));
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteHostThreads({host_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteReferenceExcerptLoaded {
                target_draft_key,
                reference,
                max_bytes,
                result,
            } => {
                let excerpt = self.finish_remote_thread_reference_excerpt(
                    target_draft_key,
                    &reference,
                    max_bytes,
                    result,
                );
                self.emit(CoreEvent::ThreadReferenceExcerptReady(excerpt));
            }
            WorkerAsyncResult::RemotePromptSent {
                host_id,
                thread_id,
                draft_key,
                draft_version,
                submission_id,
                thread_send_attempted,
                result,
            } => match result {
                Ok(_) => {
                    if !draft_key.is_empty() && !draft_key.starts_with("queued::") {
                        let _ = self.db.save_draft_versioned(
                            Some(draft_key.as_str()),
                            "",
                            draft_version as i64,
                            "[]",
                            now,
                        );
                    }
                    self.emit(CoreEvent::RemotePromptSubmitted {
                        host_id,
                        thread_id,
                        draft_key,
                        draft_version,
                        submission_id,
                    });
                }
                Err(err) => {
                    let is_transport_error = err.code == "transport" || err.status_code == 503;
                    let is_unconfirmed_timeout =
                        is_unconfirmed_remote_prompt_timeout_error(&err, thread_send_attempted);
                    self.emit(CoreEvent::RemotePromptFailed {
                        host_id,
                        thread_id,
                        draft_key,
                        submission_id,
                        message: err.to_string(),
                        is_transport_error,
                        is_unconfirmed_timeout,
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadCreated {
                host_id,
                shared_workspace_id,
                submission_id,
                result,
            } => match result {
                Ok(resp) => {
                    // P1-01 (WO-211A): Emit authoritative creation confirmation keyed by exact
                    // `submission_id` immediately so UI releases the create guard before opening
                    // the live view; an open/subscribe failure later will NEVER roll back Turn 1.
                    self.emit(CoreEvent::RemoteThreadCreated {
                        host_id: host_id.clone(),
                        shared_workspace_id: resp.shared_workspace_id.clone(),
                        thread_id: resp.thread_id.clone(),
                        submission_id,
                    });
                    self.dispatch_open_remote_thread(
                        &host_id,
                        &resp.thread_id,
                        Some(resp.shared_workspace_id),
                        DEFAULT_TRANSCRIPT_PAGE_SIZE,
                        None,
                    );
                }
                Err(err) => {
                    let is_transport_error = err.code == "transport" || err.status_code == 503;
                    self.emit(CoreEvent::RemoteThreadCreateFailed {
                        host_id,
                        shared_workspace_id,
                        submission_id,
                        message: err.to_string(),
                        is_transport_error,
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadAttachmentBytesLoaded {
                host_id,
                thread_id,
                attachment_rel_path,
                thumbnail,
                result,
            } => match result {
                Ok((mime_type, bytes)) => {
                    self.emit(CoreEvent::RemoteThreadAttachmentBytesLoaded {
                        host_id,
                        thread_id,
                        attachment_rel_path,
                        thumbnail,
                        mime_type,
                        bytes: Some(bytes),
                        error: None,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::RemoteThreadAttachmentBytesLoaded {
                        host_id,
                        thread_id,
                        attachment_rel_path,
                        thumbnail,
                        mime_type: String::new(),
                        bytes: None,
                        error: Some(err.to_string()),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadStopped {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(_) => {
                    self.emit(CoreEvent::RemoteThreadStopped { host_id, thread_id });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("StopRemoteThread({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteCapabilitiesLoaded {
                host_id,
                refresh_epoch,
                result,
            } => {
                let current_epoch = self
                    .capabilities_refresh_epoch
                    .get(&host_id)
                    .copied()
                    .unwrap_or(0);
                if refresh_epoch < current_epoch {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.emit(CoreEvent::RemoteCapabilitiesLoaded {
                            capabilities: resp,
                            refresh_epoch,
                        });
                    }
                    Err(err) => {
                        self.emit(CoreEvent::Error {
                            operation: format!("LoadRemoteCapabilities({host_id})"),
                            message: err.to_string(),
                        });
                    }
                }
            }
            WorkerAsyncResult::RemoteThreadConfigUpdated {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.remote_views.update_active_config(
                        &resp.host_id,
                        &resp.thread_id,
                        resp.model_id.clone(),
                        resp.thinking_level,
                        resp.permission_mode.clone(),
                    );
                    self.emit(CoreEvent::RemoteThreadConfigUpdated {
                        host_id: resp.host_id,
                        thread_id: resp.thread_id,
                        model_id: resp.model_id,
                        thinking_level: resp.thinking_level,
                        permission_mode: resp.permission_mode,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("UpdateRemoteThreadConfig({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteTranscriptPageLoaded {
                host_id,
                thread_id,
                is_older,
                is_newer,
                result,
            } => match result {
                Ok(page) => {
                    let reason = if is_older {
                        RemoteResyncReason::OlderHistoryPage {
                            has_more: page.has_more,
                        }
                    } else if is_newer {
                        RemoteResyncReason::NewerHistoryPage {
                            has_more: page.has_more,
                        }
                    } else {
                        RemoteResyncReason::Reconnected
                    };
                    if let Some((items, latest_seq, synced_summary, synced_pending)) = self
                        .remote_views
                        .apply_history_page(&host_id, &thread_id, page, is_older, is_newer)
                    {
                        self.peer_shared.set_remote_view_cached_items(
                            self.remote_views.cached_active_item_count(),
                        );
                        self.emit(CoreEvent::RemoteThreadResynced {
                            host_id,
                            thread_id,
                            items,
                            latest_seq,
                            thread: Some(synced_summary),
                            pending_interactions: synced_pending,
                            reason,
                        });
                    }
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteTranscriptPage({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteWorkspaceDirLoaded {
                host_id,
                shared_workspace_id,
                relative_path,
                source,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteWorkspaceDirLoaded {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        relative_path: resp.relative_path,
                        entries: resp.entries,
                        source,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::RemoteWorkspaceDirFailed {
                        host_id,
                        shared_workspace_id,
                        relative_path,
                        source,
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteWorkspaceFileLoaded {
                host_id,
                shared_workspace_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteWorkspaceFileLoaded {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        relative_path: resp.relative_path,
                        content: resp.content,
                        total_bytes: resp.total_bytes,
                        truncated: resp.truncated,
                        is_binary: resp.is_binary,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("ReadRemoteWorkspaceFile({host_id}/{shared_workspace_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadChangesLoaded {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteThreadChangesLoaded {
                        host_id: resp.host_id,
                        thread_id: resp.thread_id,
                        changes: resp.changes,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteThreadChanges({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteViewStream(signal) => {
                self.handle_remote_view_stream_signal(signal);
            }
            WorkerAsyncResult::RemoteIndexWatch(signal) => {
                self.handle_remote_index_watch_signal(signal);
            }
            WorkerAsyncResult::RemoteThreadRenamed {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.remote_views.apply_direct_update(
                        &resp.host_id,
                        &resp.thread_id,
                        &crate::peer::RemoteThreadViewUpdate::ThreadTitleUpdated {
                            title: resp.title.clone(),
                        },
                    );
                    self.emit(CoreEvent::RemoteThreadRenamed {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        thread_id: resp.thread_id,
                        title: resp.title,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_RENAME_THREAD.to_string(),
                        message: "远端主机版本较旧，暂不支持远端重命名会话".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteRenameThread({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadArchived {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    if self.remote_views.active_view().is_some_and(|v| {
                        v.host_id == resp.host_id
                            && resp
                                .archived_thread_ids
                                .iter()
                                .any(|tid| tid == &v.thread_id)
                    }) {
                        self.close_active_remote_thread_view();
                    }
                    self.emit(CoreEvent::RemoteThreadArchived {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        root_thread_id: resp.root_thread_id,
                        archived_thread_ids: resp.archived_thread_ids,
                        archived_at_ms: resp.archived_at_ms,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_ARCHIVE_THREAD.to_string(),
                        message: "远端主机版本较旧，暂不支持远端归档会话".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteArchiveThread({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadUnarchived {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteThreadUnarchived {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        root_thread_id: resp.root_thread_id,
                        restored_threads: resp.restored_threads,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_UNARCHIVE_THREAD.to_string(),
                        message: "远端主机版本较旧，暂不支持远端取消归档会话".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteUnarchiveThread({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadPinnedUpdated {
                host_id,
                thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteThreadPinnedUpdated {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        thread_id: resp.thread_id,
                        is_pinned: resp.is_pinned,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_SET_THREAD_PINNED.to_string(),
                        message: "远端主机版本较旧，暂不支持远端双向同步置顶态".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteSetThreadPinned({host_id}/{thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteThreadForked {
                host_id,
                source_thread_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteThreadForked {
                        host_id: resp.host_id,
                        shared_workspace_id: resp.shared_workspace_id,
                        thread: resp.thread,
                        fork_info: resp.fork_info,
                        excerpt_draft_text: resp.excerpt_draft_text,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_FORK_THREAD.to_string(),
                        message: "远端主机版本较旧，暂不支持远端会话分叉".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteForkThread({host_id}/{source_thread_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteScheduledTasksLoaded { host_id, result } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteScheduledTasksLoaded {
                        host_id: resp.host_id,
                        tasks: resp.tasks,
                        supported: true,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteScheduledTasksLoaded {
                        host_id,
                        tasks: Vec::new(),
                        supported: false,
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("LoadRemoteScheduledTasks({host_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteScheduledTaskTriggered {
                host_id,
                task_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteScheduledTaskTriggered {
                        host_id: resp.host_id,
                        task: resp.task,
                        run_id: resp.run_id,
                        thread_id: resp.thread_id,
                        status: resp.status,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_RUN_SCHEDULED_TASK.to_string(),
                        message: "远端主机版本较旧，暂不支持触发远端定时任务".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteRunScheduledTask({host_id}/{task_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteScheduledTaskToggled {
                host_id,
                task_id,
                result,
            } => match result {
                Ok(resp) => {
                    self.emit(CoreEvent::RemoteScheduledTaskToggled {
                        host_id: resp.host_id,
                        task: resp.task,
                    });
                }
                Err(err) if err.is_unsupported_method() => {
                    self.emit(CoreEvent::RemoteRpcUnsupported {
                        host_id,
                        method: METHOD_TOGGLE_SCHEDULED_TASK.to_string(),
                        message: "远端主机版本较旧，暂不支持启停远端定时任务".to_string(),
                    });
                }
                Err(err) => {
                    self.emit(CoreEvent::Error {
                        operation: format!("RemoteToggleScheduledTask({host_id}/{task_id})"),
                        message: err.to_string(),
                    });
                }
            },
            WorkerAsyncResult::RemoteContextProposalsLoaded {
                host_id,
                thread_id,
                view_generation,
                request_seq,
                result,
            } => {
                if !self.remote_view_generation_matches(&host_id, &thread_id, view_generation) {
                    return;
                }
                if request_seq < self.remote_proposals_latest_seq {
                    return;
                }
                self.remote_proposals_latest_seq =
                    self.remote_proposals_latest_seq.max(request_seq);
                match result {
                    Ok((pending_proposals, supported)) => {
                        self.emit(CoreEvent::RemoteContextProposalsLoaded {
                            host_id,
                            thread_id,
                            pending_proposals,
                            supported,
                            view_generation,
                            request_seq,
                        });
                    }
                    Err(err) if err.is_unsupported_method() || err.status_code == 403 => {
                        self.emit(CoreEvent::RemoteContextProposalsLoaded {
                            host_id,
                            thread_id,
                            pending_proposals: Vec::new(),
                            supported: false,
                            view_generation,
                            request_seq,
                        });
                    }
                    Err(_) => {
                        // Graceful silent empty state for best-effort proposal refresh on offline/legacy hosts.
                        self.emit(CoreEvent::RemoteContextProposalsLoaded {
                            host_id,
                            thread_id,
                            pending_proposals: Vec::new(),
                            supported: false,
                            view_generation,
                            request_seq,
                        });
                    }
                }
            }
            WorkerAsyncResult::RemoteContextProposalResolved {
                operation_id,
                host_id,
                thread_id,
                proposal_id,
                view_generation,
                request_seq,
                result,
            } => {
                if !self.remote_view_generation_matches(&host_id, &thread_id, view_generation) {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.remote_proposals_latest_seq =
                            self.remote_proposals_latest_seq.max(request_seq);
                        self.emit(CoreEvent::RemoteContextProposalResolved {
                            operation_id,
                            host_id: resp.host_id,
                            thread_id: resp.thread_id,
                            proposal_id: resp.proposal_id,
                            ok: true,
                            already_resolved: resp.already_resolved,
                            pending_proposals: resp.pending_proposals,
                            error_message: None,
                            view_generation,
                            request_seq,
                        });
                    }
                    Err(err) if err.is_unsupported_method() => {
                        self.emit(CoreEvent::RemoteContextProposalResolved {
                            operation_id,
                            host_id: host_id.clone(),
                            thread_id,
                            proposal_id,
                            ok: false,
                            already_resolved: false,
                            pending_proposals: Vec::new(),
                            error_message: Some(
                                "远端主机版本较旧，暂不支持远端审批上下文记忆提议".to_string(),
                            ),
                            view_generation,
                            request_seq,
                        });
                        self.emit(CoreEvent::RemoteRpcUnsupported {
                            host_id,
                            method: METHOD_RESOLVE_CONTEXT_PROPOSAL.to_string(),
                            message: "远端主机版本较旧，暂不支持远端审批上下文记忆提议".to_string(),
                        });
                    }
                    Err(err) => {
                        self.emit(CoreEvent::RemoteContextProposalResolved {
                            operation_id,
                            host_id,
                            thread_id,
                            proposal_id,
                            ok: false,
                            already_resolved: false,
                            pending_proposals: Vec::new(),
                            error_message: Some(err.to_string()),
                            view_generation,
                            request_seq,
                        });
                    }
                }
            }
            WorkerAsyncResult::RemotePinnedOutputsLoaded {
                host_id,
                thread_id,
                view_generation,
                request_seq,
                result,
            } => {
                if !self.remote_view_generation_matches(&host_id, &thread_id, view_generation) {
                    return;
                }
                if request_seq < self.remote_pins_latest_seq {
                    return;
                }
                self.remote_pins_latest_seq = self.remote_pins_latest_seq.max(request_seq);
                match result {
                    Ok((pinned_outputs, supported)) => {
                        self.emit(CoreEvent::RemotePinnedOutputsLoaded {
                            host_id,
                            thread_id,
                            pinned_outputs,
                            supported,
                            view_generation,
                            request_seq,
                        });
                    }
                    Err(_) => {
                        self.emit(CoreEvent::RemotePinnedOutputsLoaded {
                            host_id,
                            thread_id,
                            pinned_outputs: Vec::new(),
                            supported: false,
                            view_generation,
                            request_seq,
                        });
                    }
                }
            }
            WorkerAsyncResult::RemotePinnedOutputUpdated {
                operation_id,
                host_id,
                thread_id,
                view_generation,
                request_seq,
                result,
            } => {
                if !self.remote_view_generation_matches(&host_id, &thread_id, view_generation) {
                    return;
                }
                match result {
                    Ok(resp) => {
                        self.remote_pins_latest_seq = self.remote_pins_latest_seq.max(request_seq);
                        self.emit(CoreEvent::RemotePinnedOutputsUpdated {
                            operation_id: Some(operation_id),
                            host_id: resp.host_id,
                            thread_id: resp.thread_id,
                            pinned_outputs: resp.pinned_outputs,
                            view_generation,
                            request_seq,
                        });
                    }
                    Err(err) if err.is_unsupported_method() => {
                        self.emit(CoreEvent::RemotePinnedOutputFailed {
                            operation_id,
                            host_id,
                            thread_id,
                            message: "远端主机版本较旧，暂不支持远端消息置顶书签".to_string(),
                            unsupported: true,
                            view_generation,
                            request_seq,
                        });
                    }
                    Err(err) => {
                        self.emit(CoreEvent::RemotePinnedOutputFailed {
                            operation_id,
                            host_id,
                            thread_id,
                            message: err.to_string(),
                            unsupported: false,
                            view_generation,
                            request_seq,
                        });
                    }
                }
            }
            WorkerAsyncResult::RemoteDelegateStartFinished {
                local_delegation_id,
                target_host_id,
                caller_thread_id,
                caller_principal,
                watch_enabled,
                watch_warning,
                result,
                reply_target,
            } => {
                self.finish_remote_delegate_start(
                    &local_delegation_id,
                    &target_host_id,
                    &caller_thread_id,
                    &caller_principal,
                    watch_enabled,
                    watch_warning,
                    result,
                    reply_target,
                    now,
                );
            }
            WorkerAsyncResult::RemoteSimpleToolFinished {
                caller_thread_id,
                caller_principal,
                host_id,
                thread_id,
                watch_registration,
                result,
                reply_target,
            } => {
                self.finish_remote_simple_tool(
                    &caller_thread_id,
                    &caller_principal,
                    &host_id,
                    thread_id.as_deref(),
                    watch_registration,
                    result,
                    reply_target,
                    now,
                );
            }
            WorkerAsyncResult::RemoteDelegationReconciled { host_id, entries } => {
                self.finish_remote_delegation_reconcile(&host_id, entries, now);
            }
            WorkerAsyncResult::PeerTransportObserved { host_id, transport } => {
                if self
                    .peer_shared
                    .set_peer_active_transport(&host_id, transport)
                {
                    self.emit(CoreEvent::PeerTransportUpdated { host_id, transport });
                }
            }
            WorkerAsyncResult::PeerInviteRedeemed {
                request_id,
                invite,
                result,
            } => {
                self.finish_peer_invite_redeemed(request_id, invite, result, now);
            }
            WorkerAsyncResult::PeerHostProbed {
                host_id,
                capabilities_refresh_epoch,
                result,
            } => {
                self.finish_peer_host_probed(host_id, capabilities_refresh_epoch, result);
            }
            WorkerAsyncResult::PeerRelayStateChanged(state) => {
                self.peer_shared.set_relay_state(state.clone());
                let (relay_url, connected, message) = match state {
                    RelayRegistrationState::Disabled => (None, false, "未启用".to_string()),
                    RelayRegistrationState::Connecting { relay_url } => {
                        (Some(relay_url), false, "Relay 连接中…".to_string())
                    }
                    RelayRegistrationState::Registered { relay_url } => {
                        (Some(relay_url), true, "Relay 已注册".to_string())
                    }
                    RelayRegistrationState::Error { relay_url, message } => {
                        (Some(relay_url), false, message)
                    }
                };
                self.emit(CoreEvent::PeerRelayStatusUpdated {
                    relay_url,
                    connected,
                    message,
                });
            }
            WorkerAsyncResult::LocalSessionsScanned(summary) => {
                self.emit(CoreEvent::LocalSessionsScanned(summary));
            }
            WorkerAsyncResult::LocalSessionImportItemReady {
                batch_id,
                item_result,
            } => {
                self.local_session_workers.retain(|h| !h.is_finished());
                let Some(batch) = self.active_local_imports.get_mut(&batch_id) else {
                    return;
                };
                match item_result {
                    LocalSessionPreparedItem::Duplicate => {
                        batch.outcome.skipped_duplicate_count += 1;
                    }
                    LocalSessionPreparedItem::Failed(msg) => {
                        batch.outcome.failed_count += 1;
                        batch.outcome.errors.push(msg);
                    }
                    LocalSessionPreparedItem::Ready(item, transcript_items) => {
                        match self.db.import_local_session(&item, &transcript_items, now) {
                            Ok(Some((thread, created_ws))) => {
                                batch.outcome.imported_count += 1;
                                batch.outcome.imported_threads.push(thread);
                                if let Some(ws) = created_ws {
                                    batch.outcome.created_workspaces.push(ws);
                                }
                            }
                            Ok(None) => {
                                batch.outcome.skipped_duplicate_count += 1;
                            }
                            Err(err) => {
                                batch.outcome.failed_count += 1;
                                batch.outcome.errors.push(format!(
                                    "{} ({}): 写入失败: {err}",
                                    item.title, item.external_session_id
                                ));
                            }
                        }
                    }
                }
                batch.remaining = batch.remaining.saturating_sub(1);
                if batch.remaining == 0
                    && let Some(mut finished) = self.active_local_imports.remove(&batch_id)
                {
                    finished.outcome.workspaces = self.db.list_projects(now).unwrap_or_default();
                    self.emit(CoreEvent::LocalSessionsImported(finished.outcome));
                }
            }
            WorkerAsyncResult::AgyQuotaFetched { result, force } => {
                self.agy_quota_in_flight = false;
                self.agy_quota_done_rx = None;
                if let Some(handle) = self.agy_quota_worker.take()
                    && handle.is_finished()
                {
                    let _ = handle.join();
                }
                self.agy_quota_last_fetched_at = Some(Instant::now());
                match result {
                    Ok(snapshot) => {
                        self.agy_quota_failure_count = 0;
                        self.agy_quota = Some(snapshot.clone());
                        let _ = self.db.save_last_agy_quota(&snapshot, now);
                        self.emit(CoreEvent::AgyQuotaUpdated {
                            quota: Some(snapshot),
                            refreshing: false,
                            error: None,
                        });
                        self.refresh_and_persist_quota_backcalc_from_ledger(HarnessKind::Agy, now);
                        self.check_quota_recovery_banners(now);
                    }
                    Err(err) => {
                        let bump = if err.severe { 2 } else { 1 };
                        self.agy_quota_failure_count =
                            self.agy_quota_failure_count.saturating_add(bump).min(4);
                        if force {
                            self.emit(CoreEvent::AgyQuotaUpdated {
                                quota: self.agy_quota.clone(),
                                refreshing: false,
                                error: Some(err.message),
                            });
                        } else {
                            self.emit(CoreEvent::AgyQuotaUpdated {
                                quota: self.agy_quota.clone(),
                                refreshing: false,
                                error: if self.agy_quota.is_none() {
                                    Some(err.message)
                                } else {
                                    None
                                },
                            });
                        }
                    }
                }
            }
            WorkerAsyncResult::AgyUsageCollected {
                thread_id,
                generation,
                usage,
            } => {
                if !self.agy_usage_in_flight.remove(&thread_id) {
                    // A purge retired this job while the native reader was finishing.
                    return;
                }
                let latest_gen = self
                    .agy_usage_generations
                    .get(&thread_id)
                    .copied()
                    .unwrap_or(0);
                let should_apply = generation >= latest_gen && !usage.is_empty();
                if should_apply {
                    let prev_usage = self
                        .db
                        .load_thread_usage_metrics(&thread_id)
                        .ok()
                        .flatten();
                    let prev_cost = prev_usage
                        .as_ref()
                        .and_then(|u| u.estimated_cost_micros)
                        .unwrap_or(0);
                    let prev_tokens = prev_usage
                        .as_ref()
                        .and_then(|u| u.total_tokens)
                        .unwrap_or(0);
                    let delta_cost = usage
                        .estimated_cost_micros
                        .unwrap_or(0)
                        .saturating_sub(prev_cost);
                    let delta_tokens = usage
                        .total_tokens
                        .unwrap_or(0)
                        .saturating_sub(prev_tokens);
                    let usage_model_id = usage.last_model_id.clone();
                    let _ = self.db.update_thread_usage_metrics(&thread_id, &usage);
                    if let Some(native_win) = usage.context_window_tokens.filter(|&w| w > 0) {
                        let updated_turn_metrics =
                            if let Some(turn) = self.active_agy_turns.get_mut(&thread_id) {
                                if turn.turn_metrics.context_window_tokens != Some(native_win) {
                                    turn.turn_metrics.context_window_tokens = Some(native_win);
                                    Some(turn.turn_metrics.clone())
                                } else {
                                    None
                                }
                            } else if let Ok(Some(mut meta)) =
                                self.db.get_thread_metadata(&thread_id, now)
                            {
                                if meta.turn_metrics.context_window_tokens != Some(native_win) {
                                    meta.turn_metrics.context_window_tokens = Some(native_win);
                                    Some(meta.turn_metrics)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                        if let Some(metrics) = updated_turn_metrics {
                            // R-007 round-2: never touch `updated_at_ms` when persisting async
                            // context-window discovery on historical sessions.
                            let _ = self
                                .db
                                .update_thread_context_window_without_touching_recency(
                                    &thread_id,
                                    native_win,
                                );
                            self.emit(CoreEvent::TurnMetricsUpdated {
                                thread_id: thread_id.clone(),
                                turn_metrics: metrics,
                            });
                        }
                    }
                    let usage_permille = usage.context_usage_permille;
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: thread_id.clone(),
                        usage,
                    });
                    self.on_long_session_usage_updated(&thread_id, usage_permille, now);
                    if delta_cost > 0 || delta_tokens > 0 {
                        self.record_turn_cost_into_quota_backcalc(
                            HarnessKind::Agy,
                            usage_model_id.as_deref(),
                            delta_cost,
                            delta_tokens,
                            now,
                        );
                    }
                }
                if let Some(mut next_job) = self.agy_usage_queued.remove(&thread_id) {
                    // Refresh `previous_usage` from the latest committed SQLite snapshot before
                    // dispatching the coalesced follow-up job (R-007 round-2).
                    if let Ok(Some(committed)) = self.db.load_thread_usage_metrics(&thread_id) {
                        next_job.observation.previous_usage = Some(committed);
                    }
                    self.dispatch_agy_usage_collect_job(thread_id, next_job);
                } else {
                    self.agy_usage_generations.remove(&thread_id);
                }
            }
            WorkerAsyncResult::BtwExplainDelta {
                request_id,
                thread_id,
                delta,
            } => {
                self.handle_btw_async_delta(request_id, thread_id, delta);
            }
            WorkerAsyncResult::BtwExplainFinished {
                request_id,
                thread_id,
                ok,
                error,
            } => {
                self.handle_btw_async_finished(request_id, thread_id, ok, error);
            }
            WorkerAsyncResult::ComposerPredictionFinished {
                request_id,
                thread_id,
                last_item_seq,
                harness,
                requested_model_id,
                reported_model_id,
                reported_provider,
                suggestion,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cost_micros_override,
                duration_ms,
                completed,
            } => {
                self.handle_composer_prediction_finished(
                    request_id,
                    thread_id,
                    last_item_seq,
                    harness,
                    requested_model_id,
                    reported_model_id,
                    reported_provider,
                    suggestion,
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cost_micros_override,
                    duration_ms,
                    completed,
                    unix_epoch_ms(),
                );
            }
            WorkerAsyncResult::HandoffChainPrefixLoaded {
                load_gen,
                thread_id,
                chain,
                stitched_prefix_episodes,
            } => {
                if load_gen == self.handoff_state.prefix_load_gen {
                    self.emit(CoreEvent::HandoffChainViewLoaded {
                        thread_id,
                        chain,
                        stitched_prefix_episodes,
                    });
                }
            }
            WorkerAsyncResult::LiveCatalogRefreshed {
                harness,
                codex_models,
                models,
            } => {
                if let Some(raw_codex) = codex_models {
                    self.codex_catalog = raw_codex;
                    self.peer_shared.bump_live_catalog_epoch();
                }
                if !models.is_empty() {
                    let ids: Vec<String> = models.iter().map(|m| m.id.clone()).collect();
                    self.peer_shared.set_live_catalog_models(harness, ids);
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
            }
        }
    }

    pub(super) fn shutdown_local_session_workers(&mut self) {
        self.local_session_cancel.store(true, Ordering::Release);
        self.active_local_imports.clear();
        for handle in std::mem::take(&mut self.local_session_workers) {
            let _ = handle.join();
        }
    }

    pub(super) fn shutdown_handoff_prefix_workers(&mut self) {
        for handle in std::mem::take(&mut self.handoff_state.prefix_load_workers) {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_worker_loop(
    source: DbSource,
    cmd_rx: Receiver<UiCommand>,
    control_rx: Receiver<ControlCall>,
    peer_control_client: ControlClient,
    subscriptions: EventSubscriptionRegistry<SequencedEvent>,
    shared: Arc<SharedChannelState>,
    codex_factory: Option<CodexClientFactory>,
    codex_review_factory: Option<CodexClientFactory>,
    review_process_guard: ReviewProcessGuard,
    pi_factory: Option<PiClientFactory>,
    agy_factory: Option<AgyClientFactory>,
    acp_factories: BTreeMap<HarnessKind, AgyClientFactory>,
    pi_idle_reclaim_timeout: Option<Duration>,
    agy_idle_reclaim_timeout: Option<Duration>,
    watchdog: Watchdog,
    agy_native_home: Option<PathBuf>,
    codex_mode: CoreCodexMode,
    pi_mode: CorePiMode,
    agy_quota_mode: CoreAgyMode,
    opencode_mode: CoreOpenCodeMode,
    agy_native_reader: Arc<dyn AgyNativeStateReader>,
    agy_wake_poll_interval: Duration,
    agy_wake_expect_timeout: Duration,
    control_pipe_name: Option<String>,
    session_credentials: SessionCredentialRegistry,
    peer_identity_dir: Option<PathBuf>,
    peer_listen_addr: Option<SocketAddr>,
    allow_loopback_peer_for_test: bool,
    peer_relay_url_override: Option<String>,
    peer_relay_tls: RelayTlsConfig,
    peer_disable_direct_for_test: bool,
    enable_os_scheduler_sync: bool,
    publish_schedule_endpoint: bool,
    enable_managed_skill_sync: bool,
    enable_managed_pi_extension: bool,
    managed_skill_root: Option<PathBuf>,
    peer_shared: Arc<PeerRuntimeShared>,
    mcp_bridge_shared: Arc<crate::mcp_bridge::McpBridgeSharedState>,
) {
    let seq_gen = SeqGenerator::new();
    let db_file_path = match source {
        DbSource::File(ref path) => Some(path.clone()),
        DbSource::InMemory => None,
    };
    let effective_identity_dir = peer_identity_dir.or_else(|| match source {
        DbSource::File(ref path) => path.parent().map(|p| p.join("peer_identity")),
        DbSource::InMemory => None,
    });
    let host_identity = match effective_identity_dir {
        Some(ref dir) => HostIdentity::load_or_generate(dir).or_else(|_| HostIdentity::generate_ephemeral()),
        None => HostIdentity::generate_ephemeral(),
    }
    .expect("failed to initialize local Ed25519 host identity");
    peer_shared.set_host_identity(host_identity.clone());

    let db_res = match source {
        DbSource::File(ref path) => WorkbenchDb::open(path),
        DbSource::InMemory => WorkbenchDb::open_in_memory(),
    };
    let mut db = match db_res {
        Ok(db) => db,
        Err(err) => {
            emit_event(
                &seq_gen,
                &subscriptions,
                &shared,
                CoreEvent::Error {
                    operation: "OpenDatabase".into(),
                    message: err.to_string(),
                },
            );
            return;
        }
    };

    // M4-02 + WO-160 (R4-P1-02) crash/restart reconciliation order:
    // 1. FIRST promote any wire-in-flight `dispatched` fact receipts to `unknown` BEFORE Watch
    //    and Schedule startup recovery runs so unreconciled unknown-acceptance threads are NOT
    //    prematurely settled as Interrupted/Failed prior to native readback reconciliation!
    let boot_now = unix_epoch_ms();
    let _promoted_unknown_receipts = db
        .promote_dispatched_receipts_to_unknown_on_startup(boot_now)
        .unwrap_or_default();
    let startup_unknown_receipts = db
        .list_unresolved_unknown_fact_receipts()
        .unwrap_or_default();
    let _ = reconcile_in_flight_delegations(
        &mut db,
        "核心运行时重启，派发中委派缺少原生受理证据，已标为 UnknownDispatch（未自动重跑）",
        boot_now,
    );
    // M5-03 / WO-151 crash/restart watch reconciliation: Delivering -> Undeliverable,
    // legacy finite-deadline Armed -> upgraded to lifecycle-bound (i64::MAX),
    // already-terminal Armed -> PendingDelivery, interrupted running local Armed ->
    // PendingDelivery(Interrupted), remote Armed preserved, archived/deleted parent -> Undeliverable.
    let startup_watch_reconcile = match reconcile_watches_on_startup(&mut db, boot_now) {
        Ok(report) => Some(report),
        Err(err) => {
            emit_event(
                &seq_gen,
                &subscriptions,
                &shared,
                CoreEvent::Error {
                    operation: "ReconcileWatchesOnStartup".into(),
                    message: err.to_string(),
                },
            );
            None
        }
    };
    // Watches need the pre-crash Running state to identify interrupted targets.
    if startup_watch_reconcile.is_some()
        && let Err(err) = db.reconcile_stale_running_threads_on_startup(boot_now)
    {
        emit_event(
            &seq_gen,
            &subscriptions,
            &shared,
            CoreEvent::Error {
                operation: "ReconcileStaleRunningThreads".into(),
                message: err.to_string(),
            },
        );
    }
    let _ = db.reconcile_stale_running_scheduled_runs_on_startup(boot_now);
    let startup_timer_reconcile = match db.reconcile_thread_timers_on_startup(boot_now) {
        Ok(report) => Some(report),
        Err(err) => {
            emit_event(
                &seq_gen,
                &subscriptions,
                &shared,
                CoreEvent::Error {
                    operation: "ReconcileThreadTimersOnStartup".into(),
                    message: err.to_string(),
                },
            );
            None
        }
    };

    let schedule_endpoint_path = if publish_schedule_endpoint
        && let (Some(db_path), Some(pipe_name)) =
            (db_file_path.as_ref(), control_pipe_name.as_ref())
        && let Ok(cred) = session_credentials.issue_system_scheduler_token()
    {
        let ep_path = crate::schedule::schedule_endpoint_path_for_db(db_path);
        let endpoint = crate::schedule::ScheduleEndpointFile {
            pid: std::process::id(),
            pipe_name: pipe_name.clone(),
            token: cred.token,
            db_path: db_path.to_string_lossy().into_owned(),
            started_at_ms: boot_now,
            schema_version: Some(crate::store::schema::CURRENT_SCHEMA_VERSION),
        };
        if crate::schedule::write_schedule_endpoint_file(&ep_path, &endpoint).is_ok() {
            Some(ep_path)
        } else {
            None
        }
    } else {
        None
    };

    let peer_trust_store = peer_shared.trust_store().clone();
    let _ = peer_trust_store.sync_from_db(&db);
    let peer_net = Arc::new(PeerNetworkRuntime::new());
    let initial_peer_relay_url = if let Some(override_url) = peer_relay_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        db.set_peer_relay_url(Some(override_url), boot_now)
            .ok()
            .flatten()
    } else {
        db.get_peer_relay_url().ok().flatten()
    };
    let initial_peer_relay_token = db.get_peer_relay_token().ok().flatten();

    let initial_long_session_policy = db.get_long_session_policy().unwrap_or_default();
    let initial_long_session_enabled_threads: HashSet<String> = db
        .get_long_session_enabled_threads()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let _ = db.prune_expired_mcp_event_subscriptions(boot_now);
    let initial_mcp_bridge_config = db.get_or_init_mcp_bridge_config(boot_now).unwrap_or_default();
    let initial_mcp_subscriptions = db
        .list_mcp_event_subscriptions(boot_now)
        .unwrap_or_default();
    mcp_bridge_shared.set_bearer_token(initial_mcp_bridge_config.bearer_token.clone());
    mcp_bridge_shared.set_allow_user_turn_trigger(initial_mcp_bridge_config.allow_user_turn_trigger);
    mcp_bridge_shared.replace_subscriptions(initial_mcp_subscriptions);
    let initial_agy_quota = db.load_last_agy_quota().ok().flatten();
    if let Ok(Some(rl)) = db.load_last_codex_rate_limits() {
        shared.replace_codex_rate_limits(Some(rl));
    }
    if let Ok(samples) = db.load_quota_backcalc_samples()
        && !samples.is_empty()
    {
        shared.replace_quota_backcalc_samples(samples);
    }
    let (async_result_tx, async_result_rx) = flume::bounded::<WorkerAsyncResult>(128);

    let mut worker = CoreWorker {
        db,
        seq_gen,
        subscriptions,
        shared,
        async_result_tx,
        async_result_rx: Some(async_result_rx),
        pending_turn_launches: PendingTurnLaunchGuard::new(),
        codex_dispatch_workers: Vec::new(),
        codex_factory,
        codex_client: None,
        codex_catalog: Vec::new(),
        pi_factory,
        agy_factory,
        acp_factories,
        agy_native_home,
        codex_mode,
        pi_mode,
        agy_quota_mode,
        opencode_mode,
        btw_tasks: HashMap::new(),
        btw_finished_workers: Vec::new(),
        composer_predictor: Default::default(),
        agy_quota: initial_agy_quota,
        agy_quota_in_flight: false,
        agy_quota_worker: None,
        agy_quota_done_rx: None,
        agy_quota_last_fetched_at: None,
        agy_quota_failure_count: 0,
        price_catalog: Arc::new(ModelPriceCatalog::load_default()),
        agy_usage_generations: HashMap::new(),
        agy_usage_in_flight: HashSet::new(),
        agy_usage_queued: HashMap::new(),
        codex_last_billed_totals: HashMap::new(),
        agy_native_reader,
        agy_idle_reclaim_timeout,
        agy_wake_poll_interval,
        agy_wake_expect_timeout,
        agy_clients: HashMap::new(),
        agy_session_ids: HashMap::new(),
        agy_config_options: HashMap::new(),
        agy_available_models: HashMap::new(),
        agy_prompt_image_support: HashMap::new(),
        agy_current_modes: HashMap::new(),
        agy_pending_mode_restore: HashMap::new(),
        agy_pending_recycle_threads: HashMap::new(),
        active_agy_turns: HashMap::new(),
        pending_remote_acp_steer_replies: HashMap::new(),
        agy_inflight_tools_by_wire_id: HashMap::new(),
        agy_aborted_prompt_ids: HashMap::new(),
        pending_agy_interactions: HashMap::new(),
        agy_lifecycles: HashMap::new(),
        agy_last_activity_at: HashMap::new(),
        agy_auto_reclaim_blocked_kinds: HashMap::new(),
        agy_reclaim_done_rxs: HashMap::new(),
        agy_reclaim_workers: HashMap::new(),
        last_agy_resume_latency_ms: None,
        last_agy_resumed_session_id: None,
        agy_background_trackers: HashMap::new(),
        agy_wake_observers: HashMap::new(),
        agy_last_emitted_bg_status: HashMap::new(),
        pi_idle_reclaim_timeout,
        pi_clients: HashMap::new(),
        pi_catalog: Vec::new(),
        pi_thinking_levels: Vec::new(),
        active_pi_turns: HashMap::new(),
        next_pi_turn_token: 0,
        pi_aborted_turn_tokens: HashMap::new(),
        pi_compacting_threads: HashSet::new(),
        pi_lifecycles: HashMap::new(),
        pi_last_activity_at: HashMap::new(),
        pi_auto_reclaim_blocked_kinds: HashMap::new(),
        pi_reclaim_done_rxs: HashMap::new(),
        pi_reclaim_workers: HashMap::new(),
        last_pi_resume_latency_ms: None,
        last_pi_resumed_session_id: None,
        pending_pi_interactions: HashMap::new(),
        codex_lifecycle: ProcessLifecycleQueue::new(),
        codex_hosted_threads: HashSet::new(),
        compacting_threads: HashSet::new(),
        interrupting_turns: HashMap::new(),
        pending_codex_interrupts: Vec::new(),
        active_background_tasks: HashMap::new(),
        reclaim_done_rx: None,
        reclaim_worker: None,
        last_resume_latency_ms: None,
        last_resumed_session_id: None,
        native_to_local_thread: HashMap::new(),
        attached_native_threads: HashSet::new(),
        prediction_tails: Default::default(),
        active_turns: HashMap::new(),
        cancelled_codex_turns: HashMap::new(),
        codex_cancelled_unconfirmed_launches: HashMap::new(),
        pending_server_requests: HashMap::new(),
        pending_disconnect_checks: HashMap::new(),
        pending_disconnect_retries: HashMap::new(),
        last_completed_turn_ids: HashMap::new(),
        memory_sampler: ProcessTreeSampler::new(),
        last_memory_sample_at: Instant::now(),
        notice_seq: 0,
        control_pipe_name,
        session_credentials,
        active_delegations_by_child: HashMap::new(),
        in_flight_watch_wakes: HashMap::new(),
        in_flight_timer_wakes: HashMap::new(),
        last_posted_timer_wake_digests: HashMap::new(),
        ui_queued_message_counts: HashMap::new(),
        watchdog,
        child_turn_last_activity_at: HashMap::new(),
        host_identity,
        pairing_nonces: PairingNonceRegistry::new(),
        active_pairing_attempts: HashMap::new(),
        active_pairing_dedup_keys: HashMap::new(),
        peer_trust_store,
        peer_shared,
        peer_net,
        peer_control_client,
        remote_views: RemoteHostViewManager::new(),
        active_remote_stream: None,
        remote_stream_gen: 0,
        remote_ext_op_seq: Arc::new(AtomicU64::new(0)),
        remote_proposals_latest_seq: 0,
        remote_pins_latest_seq: 0,
        capabilities_refresh_epoch: HashMap::new(),
        remote_index_subscriptions: HashMap::new(),
        remote_index_sub_gen: 0,
        remote_watch_subscribers: HashMap::new(),
        remote_uploads: RemoteUploadStore::new(),
        peer_relay_url: initial_peer_relay_url,
        peer_relay_token: initial_peer_relay_token,
        peer_relay_tls,
        peer_disable_direct_for_test,
        next_local_import_batch_id: 0,
        active_local_imports: HashMap::new(),
        local_session_cancel: Arc::new(AtomicBool::new(false)),
        local_session_workers: Vec::new(),
        long_session_policy: initial_long_session_policy,
        long_session_enabled_threads: initial_long_session_enabled_threads,
        long_session_states: HashMap::new(),
        handoff_state: handoff::HandoffRuntimeState::default(),
        thread_mailbox: long_session::ThreadMailbox::new(),
        mcp_bridge_config: initial_mcp_bridge_config,
        mcp_bridge_shared,
        mcp_bridge_handle: None,
        mcp_bridge_last_error: None,
        db_file_path,
        enable_os_scheduler_sync,
        schedule_endpoint_path,
        active_scheduled_runs_by_thread: HashMap::new(),
        context_runtime: context_sync::ContextRuntimeState {
            enable_managed_skill_sync,
            enable_managed_pi_extension,
            managed_skill_root,
            codex_review_factory,
            review_process_guard,
            ..Default::default()
        },
    };

    worker.sync_managed_delegation_skill_if_enabled();

    if worker.enable_os_scheduler_sync {
        worker.sync_scheduled_tasks_with_os(boot_now);
    }

    if worker.mcp_bridge_config.enabled {
        worker.sync_mcp_bridge_server(boot_now, false);
        worker.emit_mcp_bridge_status(boot_now);
    }

    if let Some(listen_addr) = peer_listen_addr {
        match worker.start_peer_server(listen_addr, allow_loopback_peer_for_test) {
            Ok(bound) => {
                worker.emit(CoreEvent::PeerServerStarted {
                    host_id: worker.host_identity.host_id().to_string(),
                    listen_addr: bound.to_string(),
                });
            }
            Err(err) => {
                worker.emit(CoreEvent::Error {
                    operation: "StartPeerServer".into(),
                    message: err.to_string(),
                });
            }
        }
    }

    if worker.peer_relay_url.is_some()
        && let Err(err) = worker.start_or_update_relay_registration()
    {
        worker.emit(CoreEvent::Error {
            operation: "StartPeerRelay".into(),
            message: err.to_string(),
        });
    }

    if let Some(reconcile) = startup_watch_reconcile {
        let drain_now = unix_epoch_ms();
        for parent_tid in reconcile.pending_notify_thread_ids {
            worker.drain_pending_watches_for_parent(&parent_tid, drain_now);
        }
    }

    if let Some(reconcile) = startup_timer_reconcile {
        let drain_now = unix_epoch_ms();
        for tid in reconcile.affected_thread_ids {
            worker.emit_thread_timers_updated(&tid);
        }
        for tid in reconcile.pending_thread_ids {
            worker.drain_pending_timers_for_thread(&tid, drain_now);
        }
    }

    if !startup_unknown_receipts.is_empty() {
        worker.reconcile_startup_unknown_receipts(startup_unknown_receipts, unix_epoch_ms());
    }

    loop {
        let has_watches = has_active_or_pending_watches(&worker.db);
        let nearest_timer_wait = worker.nearest_timer_wait_duration(unix_epoch_ms());
        let has_stall_monitoring = (worker.watchdog.timeout.is_some()
            && !worker.child_turn_last_activity_at.is_empty())
            || worker.watchdog.has_pending_stall_notices();
        let input = if worker.reclaim_done_rx.is_none()
            && worker.codex_client.is_none()
            && worker.context_runtime.codex_review_client.is_none()
            && worker.pi_clients.is_empty()
            && worker.agy_clients.is_empty()
            && worker.pi_reclaim_done_rxs.is_empty()
            && worker.agy_reclaim_done_rxs.is_empty()
            && worker.pending_turn_launches.is_empty()
            && worker
                .context_runtime
                .pending_codex_compact_threads
                .is_empty()
            && !has_watches
            && !has_stall_monitoring
        {
            // Zero-polling idle wait when no Harness process has been lazily started; when a
            // future thread timer exists, sleep precisely until `nearest_timer_wait` instead of
            // polling on a fixed interval (`WO-192`).
            let mut selector = Selector::new()
                .recv(&cmd_rx, WorkerInput::Command)
                .recv(&control_rx, WorkerInput::Control);
            if let Some(ref async_rx) = worker.async_result_rx {
                selector = selector.recv(async_rx, |res| WorkerInput::Async(Box::new(res)));
            }
            match nearest_timer_wait {
                None => Some(selector.wait()),
                Some(wait) => selector.wait_timeout(wait).ok(),
            }
        } else {
            let codex_rx = worker
                .codex_client
                .as_ref()
                .map(CodexClient::clone_event_receiver);
            let codex_review_rx = worker
                .context_runtime
                .codex_review_client
                .as_ref()
                .map(CodexClient::clone_event_receiver);
            let pi_rxs: Vec<(String, Receiver<PiEvent>)> = worker
                .pi_clients
                .iter()
                .map(|(tid, client)| (tid.clone(), client.event_receiver().clone()))
                .collect();
            let agy_rxs: Vec<(String, Receiver<AgyEvent>)> = worker
                .agy_clients
                .iter()
                .map(|(tid, client)| (tid.clone(), client.event_receiver().clone()))
                .collect();
            let pi_reclaim_rxs: Vec<(String, Receiver<PiReclaimTeardownOutcome>)> = worker
                .pi_reclaim_done_rxs
                .iter()
                .map(|(tid, rx)| (tid.clone(), rx.clone()))
                .collect();
            let agy_reclaim_rxs: Vec<(String, Receiver<AgyReclaimTeardownOutcome>)> = worker
                .agy_reclaim_done_rxs
                .iter()
                .map(|(tid, rx)| (tid.clone(), rx.clone()))
                .collect();
            let mut timeout = if worker.reclaim_done_rx.is_some()
                || !worker.pi_reclaim_done_rxs.is_empty()
                || !worker.agy_reclaim_done_rxs.is_empty()
            {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(200)
            };
            if !worker.pi_clients.is_empty()
                && let Some(idle_limit) = worker.pi_idle_reclaim_timeout
            {
                let half = idle_limit / 2;
                let adaptive = half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                timeout = timeout.min(adaptive);
            }
            if !worker.agy_clients.is_empty() {
                if let Some(idle_limit) = worker.agy_idle_reclaim_timeout {
                    let half = idle_limit / 2;
                    let adaptive =
                        half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                    timeout = timeout.min(adaptive);
                }
                let has_agy_watch = worker
                    .agy_background_trackers
                    .values()
                    .any(AgyBackgroundTracker::has_active_work)
                    || worker
                        .agy_wake_observers
                        .values()
                        .any(|obs| obs.is_observing() || obs.last_native_status() == AgyNativeStatus::Running)
                    || has_watches;
                if has_agy_watch {
                    let adaptive = worker
                        .agy_wake_poll_interval
                        .clamp(Duration::from_millis(20), Duration::from_millis(200));
                    timeout = timeout.min(adaptive);
                }
            }
            if has_watches {
                timeout = timeout.min(Duration::from_millis(100));
            }
            if has_stall_monitoring
                && let Some(stall_limit) = worker.watchdog.timeout
            {
                let half = stall_limit.min(worker.watchdog.window) / 2;
                let adaptive = half.clamp(Duration::from_millis(20), Duration::from_millis(200));
                timeout = timeout.min(adaptive);
            }
            if let Some(timer_wait) = nearest_timer_wait {
                timeout = timeout.min(timer_wait);
            }

            let mut selector = Selector::new()
                .recv(&cmd_rx, WorkerInput::Command)
                .recv(&control_rx, WorkerInput::Control);
            if let Some(ref async_rx) = worker.async_result_rx {
                selector = selector.recv(async_rx, |res| WorkerInput::Async(Box::new(res)));
            }
            if let Some(ref reclaim_rx) = worker.reclaim_done_rx {
                selector = selector.recv(reclaim_rx, WorkerInput::ReclaimDone);
            }
            if let Some(ref rx) = codex_rx {
                selector = selector.recv(rx, |ev| WorkerInput::Codex {
                    role: CodexClientRole::Standard,
                    event: ev,
                });
            }
            if let Some(ref rx) = codex_review_rx {
                selector = selector.recv(rx, |ev| WorkerInput::Codex {
                    role: CodexClientRole::ReadOnlyReview,
                    event: ev,
                });
            }
            for (tid, rx) in &pi_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::Pi {
                    thread_id: tid_owned.clone(),
                    event: res,
                });
            }
            for (tid, rx) in &agy_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::Agy {
                    thread_id: tid_owned.clone(),
                    event: res,
                });
            }
            for (tid, rx) in &pi_reclaim_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::PiReclaimDone {
                    thread_id: tid_owned.clone(),
                    outcome: res,
                });
            }
            for (tid, rx) in &agy_reclaim_rxs {
                let tid_owned = tid.clone();
                selector = selector.recv(rx, move |res| WorkerInput::AgyReclaimDone {
                    thread_id: tid_owned.clone(),
                    outcome: res,
                });
            }
            selector.wait_timeout(timeout).ok()
        };

        match input {
            Some(WorkerInput::Command(Ok(UiCommand::Shutdown)))
            | Some(WorkerInput::Command(Err(_))) => {
                worker
                    .shared
                    .shutdown_requested
                    .store(true, Ordering::Release);
                if let Some(ref ep_path) = worker.schedule_endpoint_path {
                    crate::schedule::remove_schedule_endpoint_file_if_owned(
                        ep_path,
                        std::process::id(),
                    );
                }
                worker.flush_drafts();
                worker.abort_active_pairing_attempts();
                worker.stop_mcp_bridge_server();
                worker.stop_all_remote_thread_index_subscriptions();
                worker.close_active_remote_thread_view();
                worker.stop_relay_registration();
                worker.stop_peer_server();
                drop(worker.async_result_rx.take());
                worker.shutdown_btw_tasks();
                worker.shutdown_composer_predictions();
                worker.shutdown_local_session_workers();
                worker.shutdown_handoff_prefix_workers();
                worker.shutdown_codex_review();
                worker.shutdown_codex();
                worker.shutdown_all_pi();
                worker.shutdown_all_agy();
                worker.emit(CoreEvent::ShutdownComplete);
                break;
            }
            Some(WorkerInput::Command(Ok(cmd))) => {
                worker.handle_command(cmd);
                worker.flush_drafts();
            }
            Some(WorkerInput::Control(Ok(call))) => {
                worker.handle_control_call(call);
            }
            Some(WorkerInput::Control(Err(_))) => {}
            Some(WorkerInput::Async(res)) => {
                if let Ok(async_res) = *res {
                    worker.handle_worker_async_result(async_res, unix_epoch_ms());
                }
            }
            Some(WorkerInput::Codex {
                role,
                event: Ok(ev),
            }) => {
                if !worker.handle_watchdog_codex_event(&ev) {
                    worker.handle_codex_event_for_role(role, ev);
                }
            }
            Some(WorkerInput::Codex {
                role,
                event: Err(_),
            }) => {
                worker.handle_codex_disconnect_for_role(
                    role,
                    "Codex 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::Pi {
                thread_id,
                event: Ok(ev),
            }) => {
                worker.handle_pi_event(thread_id, ev);
            }
            Some(WorkerInput::Pi {
                thread_id,
                event: Err(_),
            }) => {
                worker.handle_pi_disconnect(
                    thread_id,
                    "Pi 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::Agy {
                thread_id,
                event: Ok(ev),
            }) => {
                worker.handle_agy_event(thread_id, ev);
            }
            Some(WorkerInput::Agy {
                thread_id,
                event: Err(_),
            }) => {
                worker.handle_agy_disconnect(
                    thread_id,
                    "agy 事件通道意外断开".to_string(),
                    Vec::new(),
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::ReclaimDone(Ok(outcome))) => {
                worker.handle_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::ReclaimDone(Err(_))) => {
                worker.handle_reclaim_completed(
                    ReclaimTeardownOutcome {
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                    },
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::PiReclaimDone {
                outcome: Ok(outcome),
                ..
            }) => {
                worker.handle_pi_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::PiReclaimDone {
                thread_id,
                outcome: Err(_),
            }) => {
                worker.handle_pi_reclaim_completed(
                    PiReclaimTeardownOutcome {
                        thread_id,
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some("Pi 回收后台线程异常退出".to_string()),
                        elapsed_ms: 0,
                        auto_triggered: false,
                    },
                    unix_epoch_ms(),
                );
            }
            Some(WorkerInput::AgyReclaimDone {
                outcome: Ok(outcome),
                ..
            }) => {
                worker.handle_agy_reclaim_completed(outcome, unix_epoch_ms());
            }
            Some(WorkerInput::AgyReclaimDone {
                thread_id,
                outcome: Err(_),
            }) => {
                let now = unix_epoch_ms();
                let harness = worker.acp_harness_for_thread(&thread_id, now);
                worker.handle_agy_reclaim_completed(
                    AgyReclaimTeardownOutcome {
                        thread_id,
                        harness,
                        ok: false,
                        remaining_pids: Vec::new(),
                        error: Some(format!("{} 回收后台线程异常退出", harness.label())),
                        elapsed_ms: 0,
                        auto_triggered: false,
                    },
                    now,
                );
            }
            None => {}
        }

        worker.tick_timers();

        if worker.shared.shutdown_requested.load(Ordering::Acquire) && cmd_rx.is_empty() {
            if let Some(ref ep_path) = worker.schedule_endpoint_path {
                crate::schedule::remove_schedule_endpoint_file_if_owned(
                    ep_path,
                    std::process::id(),
                );
            }
            worker.flush_drafts();
            worker.abort_active_pairing_attempts();
            worker.stop_mcp_bridge_server();
            worker.close_active_remote_thread_view();
            worker.stop_relay_registration();
            worker.stop_peer_server();
            drop(worker.async_result_rx.take());
            worker.shutdown_btw_tasks();
            worker.shutdown_composer_predictions();
            worker.shutdown_local_session_workers();
            worker.shutdown_handoff_prefix_workers();
            worker.shutdown_codex_review();
            worker.shutdown_codex();
            worker.shutdown_all_pi();
            worker.shutdown_all_agy();
            worker.emit(CoreEvent::ShutdownComplete);
            break;
        }
    }
}
