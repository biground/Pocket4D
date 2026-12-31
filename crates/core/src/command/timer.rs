//! Zero-polling in-session wake timer scheduling, non-preemptive user-first delivery,
//! and control-plane tool handlers (`WO-192`).

use crate::model::WORKBENCH_TIMER_WAKE_PREFIX;
use crate::store::{
    MAX_TIMER_DELAY_SECS, MAX_TIMER_DELIVERY_RETRIES, RegisterThreadTimerOutcome,
    RegisterThreadTimerRequest, ThreadTimerListFilter, ThreadTimerRecord,
    format_timer_fire_timestamp, parse_wake_at_local_to_epoch_ms,
};

use super::*;

#[derive(Debug, Clone)]
pub(super) struct InFlightTimerWake {
    pub timer_ids: Vec<String>,
    pub harness: HarnessKind,
    pub codex_launch_id: Option<u64>,
    pub dispatch_attempted: bool,
    pub wake_digest: Option<String>,
}

/// Formats one or more due timers for the same thread into a structured `[workbench timer wake]`
/// wake message carrying `timer_id`, `scheduled_for`, and the original task description.
pub(crate) fn format_timer_wake_message(timers: &[ThreadTimerRecord]) -> String {
    let mut out = format!("{WORKBENCH_TIMER_WAKE_PREFIX} Scheduled wake timer(s) fired for this thread:\n");
    for timer in timers {
        let scheduled_for = format_timer_fire_timestamp(timer.next_fire_at_ms);
        out.push_str(&format!(
            "- timer_id={} | scheduled_for={} (epoch_ms={})\n  {}\n",
            timer.id,
            scheduled_for,
            timer.next_fire_at_ms,
            timer.message.trim()
        ));
    }
    out.trim_end().to_string()
}

impl CoreWorker {
    pub(super) fn emit_thread_timers_updated(&self, thread_id: &str) {
        let timers = self
            .db
            .list_active_thread_timers_for_thread(thread_id)
            .unwrap_or_default();
        self.emit(CoreEvent::ThreadTimersUpdated {
            thread_id: thread_id.to_string(),
            timers,
        });
    }

    /// Returns `true` when `thread_id` is NOT idle and therefore MUST defer timer wake delivery
    /// (user-first, non-preemptive invariant).
    pub(super) fn is_thread_busy_for_timer_wake(
        &self,
        thread_id: &str,
        meta: &ThreadSummary,
    ) -> bool {
        meta.state.is_running()
            || meta.state == ThreadRunState::NeedsAttention
            || meta.has_pending_interactions()
            || self.in_flight_timer_wakes.contains_key(thread_id)
            || self.is_thread_busy_for_watch_wake(thread_id, meta.harness)
            || self.shared.has_deferred_codex_prompts(thread_id)
            || self
                .pi_lifecycles
                .get(thread_id)
                .is_some_and(|q| q.queued_prompt_count() > 0)
            || self
                .agy_lifecycles
                .get(thread_id)
                .is_some_and(|q| q.queued_prompt_count() > 0)
            || self.thread_mailbox.has_ready_batch(thread_id)
            || self
                .ui_queued_message_counts
                .get(thread_id)
                .copied()
                .unwrap_or(0)
                > 0
    }

    /// Computes the exact minimum wait duration until the next timer deadline without polling.
    ///
    /// - Returns `None` when no `armed` timer, future retry backoff, or immediately drainable
    ///   `pending_delivery` timer exists (preserving zero-polling `selector.wait()`).
    /// - Never returns `Some(Duration::ZERO)` for a `pending_delivery` timer whose thread is
    ///   currently busy/blocked (avoiding CPU spin loops; those drain event-driven on idle).
    pub(super) fn nearest_timer_wait_duration(&self, now_ms: i64) -> Option<Duration> {
        let mut best_ms: Option<u64> = None;
        let mut consider = |ms: u64| {
            best_ms = Some(best_ms.map_or(ms, |prev| prev.min(ms)));
        };

        if let Ok(Some(fire_at_ms)) = self.db.earliest_armed_timer_fire_at_ms() {
            let delta = fire_at_ms.saturating_sub(now_ms).max(0) as u64;
            consider(delta);
        }

        if let Ok(pending_rows) = self.db.list_pending_delivery_timer_readiness() {
            for (tid, ready_at_ms) in pending_rows {
                if ready_at_ms > now_ms {
                    let delta = (ready_at_ms - now_ms) as u64;
                    consider(delta);
                } else if let Ok(Some(meta)) = self.db.get_thread_metadata(&tid, now_ms)
                    && matches!(self.db.get_thread_archived_at_ms(&tid), Ok(None))
                    && !self.is_thread_busy_for_timer_wake(&tid, &meta)
                    && self.has_harness_factory(meta.harness)
                {
                    consider(0);
                }
            }
        }

        best_ms.map(Duration::from_millis)
    }

    /// Promotes any due `armed` timers to `pending_delivery` and drains eligible idle threads.
    pub(super) fn tick_thread_timers(&mut self, now_ms: i64) {
        if let Ok(promoted) = self.db.promote_due_armed_timers(now_ms)
            && !promoted.is_empty()
        {
            let mut promoted_threads: Vec<String> = Vec::new();
            for rec in promoted {
                if !promoted_threads.contains(&rec.thread_id) {
                    promoted_threads.push(rec.thread_id);
                }
            }
            for tid in promoted_threads {
                self.emit_thread_timers_updated(&tid);
            }
        }
        self.drain_all_pending_timers(now_ms);
    }

    pub(super) fn drain_all_pending_timers(&mut self, now_ms: i64) {
        let Ok(thread_ids) = self.db.list_ready_pending_timer_thread_ids(now_ms) else {
            return;
        };
        for tid in thread_ids {
            self.drain_pending_timers_for_thread(&tid, now_ms);
        }
    }

    pub(super) fn drain_pending_timers_for_thread(&mut self, thread_id: &str, now_ms: i64) {
        let thread_meta = match self.db.get_thread_metadata(thread_id, now_ms) {
            Ok(Some(meta)) => {
                if matches!(self.db.get_thread_archived_at_ms(thread_id), Ok(Some(_))) {
                    self.in_flight_timer_wakes.remove(thread_id);
                    let _ = self.db.mark_thread_timers_undeliverable_for_thread(
                        thread_id,
                        "目标会话已归档，未触发定时唤醒",
                        now_ms,
                    );
                    self.emit_thread_timers_updated(thread_id);
                    return;
                }
                meta
            }
            Ok(None) => {
                self.in_flight_timer_wakes.remove(thread_id);
                let _ = self.db.mark_thread_timers_undeliverable_for_thread(
                    thread_id,
                    "目标会话已不存在，无法投递定时唤醒",
                    now_ms,
                );
                self.emit_thread_timers_updated(thread_id);
                return;
            }
            Err(_) => return,
        };

        if self.is_thread_busy_for_timer_wake(thread_id, &thread_meta) {
            return;
        }
        if !self.has_harness_factory(thread_meta.harness) {
            return;
        }

        let claimed = match self.db.claim_pending_timers_for_thread(thread_id, now_ms) {
            Ok(list) => list,
            Err(err) => {
                self.emit(CoreEvent::Error {
                    operation: "ClaimPendingTimers".into(),
                    message: err.to_string(),
                });
                return;
            }
        };
        if claimed.is_empty() {
            return;
        }
        self.emit_thread_timers_updated(thread_id);

        let timer_ids: Vec<String> = claimed.iter().map(|t| t.id.clone()).collect();
        let wake_message = format_timer_wake_message(&claimed);
        let wake_digest = crate::peer::sha256_hex(wake_message.as_bytes());
        let already_posted = claimed.iter().all(|t| t.retry_count > 0)
            && self
                .last_posted_timer_wake_digests
                .get(thread_id)
                .map(String::as_str)
                == Some(wake_digest.as_str());
        let origin = SubmitOrigin::TimerWake {
            timer_ids: timer_ids.clone(),
        };

        let submitted_thread = if already_posted {
            thread_meta
        } else {
            let (submitted_thread, user_item, created_new_thread) = match self.db.submit_prompt(
                &thread_meta.workspace_id,
                Some(&thread_meta.id),
                &wake_message,
                thread_meta.harness,
                thread_meta.model_id.as_deref(),
                thread_meta.thinking_level,
                &origin,
                now_ms,
            ) {
                Ok(res) => res,
                Err(err) => {
                    let err_msg = err.to_string();
                    if let Ok(report) = self.db.record_thread_timer_delivery_failure(
                        &timer_ids,
                        Some(&err_msg),
                        now_ms,
                    ) && !report.tripped_undeliverable.is_empty()
                    {
                        self.persist_timer_circuit_breaker_notice(thread_id, &err_msg, now_ms);
                    }
                    self.emit_thread_timers_updated(thread_id);
                    return;
                }
            };
            self.last_posted_timer_wake_digests
                .insert(submitted_thread.id.clone(), wake_digest.clone());
            self.emit(CoreEvent::PromptSubmitted {
                thread: submitted_thread.clone(),
                user_item,
                created_new_thread,
                origin,
            });
            submitted_thread
        };

        self.in_flight_timer_wakes.insert(
            submitted_thread.id.clone(),
            InFlightTimerWake {
                timer_ids,
                harness: submitted_thread.harness,
                codex_launch_id: None,
                dispatch_attempted: false,
                wake_digest: Some(wake_digest),
            },
        );

        let model_id = submitted_thread.model_id.clone();
        let thinking_level = submitted_thread.thinking_level;
        self.enqueue_and_dispatch_prompt(
            submitted_thread,
            wake_message,
            model_id,
            thinking_level,
            now_ms,
        );
    }

    pub(super) fn persist_timer_circuit_breaker_notice(
        &mut self,
        thread_id: &str,
        reason: &str,
        now_ms: i64,
    ) {
        self.persist_and_emit_notice(
            thread_id,
            "timer-delivery-failed",
            format!(
                "定时唤醒连续投递失败 {MAX_TIMER_DELIVERY_RETRIES} 次，已停止重试：{reason}"
            ),
            now_ms,
        );
    }

    pub(super) fn complete_in_flight_timer_wake_delivered(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) {
        let Some(in_flight) = self.in_flight_timer_wakes.remove(thread_id) else {
            return;
        };
        if self
            .last_posted_timer_wake_digests
            .get(thread_id)
            .is_some_and(|d| Some(d.as_str()) == in_flight.wake_digest.as_deref())
        {
            self.last_posted_timer_wake_digests.remove(thread_id);
        }
        if let Err(err) = self
            .db
            .mark_thread_timers_delivered(&in_flight.timer_ids, now_ms)
        {
            let _ = self.db.mark_thread_timers_undeliverable(
                &in_flight.timer_ids,
                &format!("定时唤醒已提交但持久化 delivered 失败：{err}"),
                now_ms,
            );
        }
        self.emit_thread_timers_updated(thread_id);
    }

    pub(super) fn revert_in_flight_timer_wake_to_pending(
        &mut self,
        thread_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> WatchWakeFailureAction {
        let Some(in_flight) = self.in_flight_timer_wakes.remove(thread_id) else {
            return WatchWakeFailureAction::NotAWatchWake;
        };
        let action = match self.db.record_thread_timer_delivery_failure(
            &in_flight.timer_ids,
            Some(reason),
            now_ms,
        ) {
            Ok(report) if !report.tripped_undeliverable.is_empty() => {
                self.last_posted_timer_wake_digests.remove(thread_id);
                self.persist_timer_circuit_breaker_notice(thread_id, reason, now_ms);
                WatchWakeFailureAction::CircuitBroken
            }
            _ => WatchWakeFailureAction::RetryScheduled,
        };
        self.emit_thread_timers_updated(thread_id);
        action
    }

    pub(super) fn handle_in_flight_timer_wake_on_disconnect(
        &mut self,
        thread_id: &str,
        harness_label: &str,
        reason: &str,
        now_ms: i64,
    ) {
        let Some(in_flight) = self.in_flight_timer_wakes.remove(thread_id) else {
            return;
        };
        if in_flight.dispatch_attempted {
            self.last_posted_timer_wake_digests.remove(thread_id);
            let _ = self.db.mark_thread_timers_undeliverable(
                &in_flight.timer_ids,
                &format!("{harness_label} 定时唤醒派发途中连接断开，受理未知（未自动重发）：{reason}"),
                now_ms,
            );
        } else if let Ok(report) = self.db.record_thread_timer_delivery_failure(
            &in_flight.timer_ids,
            Some(reason),
            now_ms,
        ) && !report.tripped_undeliverable.is_empty()
        {
            self.last_posted_timer_wake_digests.remove(thread_id);
            self.persist_timer_circuit_breaker_notice(thread_id, reason, now_ms);
        }
        self.emit_thread_timers_updated(thread_id);
    }

    pub(super) fn fail_in_flight_timer_wake_undeliverable(
        &mut self,
        thread_id: &str,
        reason: &str,
        now_ms: i64,
    ) {
        let Some(in_flight) = self.in_flight_timer_wakes.remove(thread_id) else {
            return;
        };
        self.last_posted_timer_wake_digests.remove(thread_id);
        let _ = self
            .db
            .mark_thread_timers_undeliverable(&in_flight.timer_ids, reason, now_ms);
        self.emit_thread_timers_updated(thread_id);
    }

    pub(super) fn handle_cancel_thread_timer_ui(
        &mut self,
        thread_id: &str,
        timer_id: &str,
        now_ms: i64,
    ) -> Result<Option<CoreEvent>, String> {
        let cancelled = self
            .db
            .cancel_thread_timer(timer_id, Some(thread_id), Some("用户从界面手动取消"), now_ms)
            .map_err(|e| e.to_string())?;
        if cancelled.is_none() {
            return Err(format!("未找到定时唤醒 '{timer_id}'"));
        }
        let timers = self
            .db
            .list_active_thread_timers_for_thread(thread_id)
            .map_err(|e| e.to_string())?;
        Ok(Some(CoreEvent::ThreadTimersUpdated {
            thread_id: thread_id.to_string(),
            timers,
        }))
    }

    pub(super) fn register_thread_timer_and_notify(
        &mut self,
        req: &RegisterThreadTimerRequest,
        now_ms: i64,
    ) -> Result<RegisterThreadTimerOutcome, StoreError> {
        let outcome = self.db.register_thread_timer(req, now_ms)?;
        let tid = outcome.record().thread_id.clone();
        self.emit_thread_timers_updated(&tid);
        if outcome.record().next_fire_at_ms <= now_ms {
            self.tick_thread_timers(now_ms);
        }
        Ok(outcome)
    }

    pub(super) fn handle_schedule_wake_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        arguments: &serde_json::Value,
        now_ms: i64,
    ) -> SessionToolReply {
        let message = arguments
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(message) = message else {
            return SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_arguments",
                    "message": "schedule_wake requires non-empty 'message'",
                    "caller_thread_id": caller_thread_id,
                }),
            );
        };

        let raw_after = arguments.get("after_seconds").filter(|v| !v.is_null());
        let raw_at = arguments
            .get("at")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let raw_fire_at_ms = arguments.get("fire_at_ms").filter(|v| !v.is_null());

        let specified_modes =
            usize::from(raw_after.is_some()) + usize::from(raw_at.is_some() || raw_fire_at_ms.is_some());
        if specified_modes != 1 {
            return SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_arguments",
                    "message": "schedule_wake requires exactly one of 'after_seconds' or 'at'",
                    "caller_thread_id": caller_thread_id,
                }),
            );
        }

        let next_fire_at_ms = if let Some(after_val) = raw_after {
            let secs = after_val
                .as_i64()
                .or_else(|| after_val.as_str().and_then(|s| s.trim().parse::<i64>().ok()));
            let Some(secs) = secs else {
                return SessionToolReply::err(
                    400,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": "'after_seconds' must be a positive integer",
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            };
            if secs <= 0 || secs > MAX_TIMER_DELAY_SECS {
                return SessionToolReply::err(
                    400,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": format!("'after_seconds' must be between 1 and {MAX_TIMER_DELAY_SECS}"),
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            }
            now_ms.saturating_add(secs.saturating_mul(1000))
        } else if let Some(ms_val) = raw_fire_at_ms {
            let Some(ms) = ms_val.as_i64() else {
                return SessionToolReply::err(
                    400,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": "'fire_at_ms' must be an integer Unix epoch ms",
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            };
            if ms <= now_ms {
                return SessionToolReply::err(
                    400,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": "scheduled wake time must be in the future",
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            }
            if ms.saturating_sub(now_ms) > MAX_TIMER_DELAY_SECS.saturating_mul(1000) {
                return SessionToolReply::err(
                    400,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 400,
                        "error": "invalid_arguments",
                        "message": format!("scheduled wake time exceeds maximum {MAX_TIMER_DELAY_SECS}s horizon"),
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            }
            ms
        } else {
            let at_str = raw_at.expect("checked specified_modes == 1");
            match parse_wake_at_local_to_epoch_ms(at_str, now_ms) {
                Ok(ms) if ms <= now_ms => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": format!("scheduled wake time '{at_str}' is already in the past"),
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
                Ok(ms) if ms.saturating_sub(now_ms) > MAX_TIMER_DELAY_SECS.saturating_mul(1000) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": format!("scheduled wake time exceeds maximum {MAX_TIMER_DELAY_SECS}s horizon"),
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
                Ok(ms) => ms,
                Err(msg) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": msg,
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
            }
        };

        let target_thread_id = match arguments
            .get("thread_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw_tid) => match parse_thread_reference_target(raw_tid) {
                Ok(parsed) if parsed.host_id.is_none() => parsed.thread_id,
                Ok(_) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "schedule_wake only supports local threads",
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
                Err(msg) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": msg,
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
            },
            None => caller_thread_id.to_string(),
        };

        if target_thread_id != caller_thread_id
            && !self.is_caller_authorized_for_thread(
                caller_thread_id,
                caller_principal,
                &target_thread_id,
            )
        {
            return SessionToolReply::err(
                403,
                serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "forbidden",
                    "message": format!(
                        "caller '{caller_thread_id}' is not authorized to schedule wake timers for thread '{target_thread_id}'"
                    ),
                    "caller_thread_id": caller_thread_id,
                }),
            );
        }

        let Some(target_meta) = self
            .db
            .get_thread_metadata(&target_thread_id, now_ms)
            .ok()
            .flatten()
        else {
            return SessionToolReply::err(
                404,
                serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "not_found",
                    "message": format!("thread '{target_thread_id}' not found"),
                    "caller_thread_id": caller_thread_id,
                }),
            );
        };

        if matches!(
            self.db.get_thread_archived_at_ms(&target_thread_id),
            Ok(Some(_))
        ) {
            return SessionToolReply::err(
                409,
                serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "thread_archived",
                    "message": format!("thread '{target_thread_id}' is archived"),
                    "caller_thread_id": caller_thread_id,
                }),
            );
        }

        // Reject threads currently inside an active delegated child execution lifecycle so child
        // delegations complete and report back to their parent instead of self-scheduling delays.
        let is_active_delegated_child = self
            .active_delegations_by_child
            .contains_key(&target_thread_id)
            || self
                .db
                .is_thread_in_active_delegation_lifecycle(&target_thread_id)
                .unwrap_or(false)
            || (target_meta.parent_thread_id.is_some()
                && target_meta.delegation_phase.is_some_and(|p| !p.is_terminal()));
        if is_active_delegated_child {
            return SessionToolReply::err(
                403,
                serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "delegated_child_timer_forbidden",
                    "message": "处于委派执行生命周期中的子会话禁止注册会话内定时唤醒；请完成本轮并由父会话统一调度",
                    "caller_thread_id": caller_thread_id,
                }),
            );
        }

        let request_id = arguments
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let req = RegisterThreadTimerRequest {
            thread_id: target_thread_id,
            request_id,
            message: message.to_string(),
            next_fire_at_ms,
        };
        match self.register_thread_timer_and_notify(&req, now_ms) {
            Ok(outcome) => {
                let deduplicated = outcome.is_existing();
                let timer = outcome.into_record();
                SessionToolReply::ok(serde_json::json!({
                    "ok": true,
                    "timer_id": timer.id,
                    "thread_id": timer.thread_id,
                    "next_fire_at_ms": timer.next_fire_at_ms,
                    "scheduled_for": format_timer_fire_timestamp(timer.next_fire_at_ms),
                    "state": timer.state.code(),
                    "deduplicated": deduplicated,
                    "timer": timer,
                }))
            }
            Err(StoreError::NotFound(msg)) => SessionToolReply::err(
                404,
                serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "not_found",
                    "message": msg,
                    "caller_thread_id": caller_thread_id,
                }),
            ),
            Err(StoreError::InvalidInput(msg)) => SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_arguments",
                    "message": msg,
                    "caller_thread_id": caller_thread_id,
                }),
            ),
            Err(err) => SessionToolReply::err(
                500,
                serde_json::json!({
                    "ok": false,
                    "status_code": 500,
                    "error": "store_error",
                    "message": err.to_string(),
                    "caller_thread_id": caller_thread_id,
                }),
            ),
        }
    }

    pub(super) fn handle_schedule_wake_list_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        arguments: &serde_json::Value,
        _now_ms: i64,
    ) -> SessionToolReply {
        let include_terminal = arguments
            .get("include_terminal")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let limit = arguments
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map(|n| n as usize);
        let target_thread_id = match arguments
            .get("thread_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw_tid) => match parse_thread_reference_target(raw_tid) {
                Ok(parsed) if parsed.host_id.is_none() => parsed.thread_id,
                Ok(_) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "schedule list only supports local threads",
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
                Err(msg) => {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": msg,
                            "caller_thread_id": caller_thread_id,
                        }),
                    );
                }
            },
            None => caller_thread_id.to_string(),
        };

        if target_thread_id != caller_thread_id
            && !self.is_caller_authorized_for_thread(
                caller_thread_id,
                caller_principal,
                &target_thread_id,
            )
        {
            return SessionToolReply::err(
                403,
                serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "forbidden",
                    "message": format!(
                        "caller '{caller_thread_id}' is not authorized to list timers for thread '{target_thread_id}'"
                    ),
                    "caller_thread_id": caller_thread_id,
                }),
            );
        }

        let filter = ThreadTimerListFilter {
            thread_id: Some(target_thread_id.clone()),
            include_terminal,
            limit,
        };
        match self.db.list_thread_timers(&filter) {
            Ok(timers) => SessionToolReply::ok(serde_json::json!({
                "ok": true,
                "thread_id": target_thread_id,
                "include_terminal": include_terminal,
                "timers": timers,
            })),
            Err(err) => SessionToolReply::err(
                500,
                serde_json::json!({
                    "ok": false,
                    "status_code": 500,
                    "error": "store_error",
                    "message": err.to_string(),
                    "caller_thread_id": caller_thread_id,
                }),
            ),
        }
    }

    pub(super) fn handle_schedule_cancel_tool(
        &mut self,
        caller_thread_id: &str,
        caller_principal: &str,
        arguments: &serde_json::Value,
        now_ms: i64,
    ) -> SessionToolReply {
        let timer_id = arguments
            .get("timer_id")
            .or_else(|| arguments.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(timer_id) = timer_id else {
            return SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_arguments",
                    "message": "schedule_cancel requires non-empty 'timer_id'",
                    "caller_thread_id": caller_thread_id,
                }),
            );
        };
        let reason = arguments
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let existing = match self.db.get_thread_timer(timer_id) {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                return SessionToolReply::err(
                    404,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 404,
                        "error": "not_found",
                        "message": format!("timer '{timer_id}' not found"),
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            }
            Err(err) => {
                return SessionToolReply::err(
                    500,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 500,
                        "error": "store_error",
                        "message": err.to_string(),
                        "caller_thread_id": caller_thread_id,
                    }),
                );
            }
        };

        if existing.thread_id != caller_thread_id
            && !self.is_caller_authorized_for_thread(
                caller_thread_id,
                caller_principal,
                &existing.thread_id,
            )
        {
            return SessionToolReply::err(
                403,
                serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "forbidden",
                    "message": format!(
                        "caller '{caller_thread_id}' is not authorized to cancel timer '{timer_id}'"
                    ),
                    "caller_thread_id": caller_thread_id,
                }),
            );
        }

        match self
            .db
            .cancel_thread_timer(timer_id, Some(&existing.thread_id), reason, now_ms)
        {
            Ok(Some(updated)) => {
                self.emit_thread_timers_updated(&updated.thread_id);
                SessionToolReply::ok(serde_json::json!({
                    "ok": true,
                    "timer_id": updated.id,
                    "thread_id": updated.thread_id,
                    "state": updated.state.code(),
                    "timer": updated,
                }))
            }
            Ok(None) => SessionToolReply::err(
                404,
                serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "not_found",
                    "message": format!("timer '{timer_id}' not found"),
                    "caller_thread_id": caller_thread_id,
                }),
            ),
            Err(StoreError::InvalidInput(msg)) => SessionToolReply::err(
                409,
                serde_json::json!({
                    "ok": false,
                    "status_code": 409,
                    "error": "conflict",
                    "message": msg,
                    "caller_thread_id": caller_thread_id,
                }),
            ),
            Err(err) => SessionToolReply::err(
                500,
                serde_json::json!({
                    "ok": false,
                    "status_code": 500,
                    "error": "store_error",
                    "message": err.to_string(),
                    "caller_thread_id": caller_thread_id,
                }),
            ),
        }
    }
}
