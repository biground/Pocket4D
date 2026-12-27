//! CoreWorker handlers for system-level scheduled tasks, OS scheduler bidirectional sync,
//! live trigger dispatch, ordered model fallback execution, save confirmation receipts,
//! and terminal run settlement (`WO-159`/`WO-223`).

use crate::schedule::{
    NoopOsSchedulerDriver, OsSchedulerContext, OsSchedulerDriver, OsSchedulerKind, OsSyncState,
    SYSTEM_SCHEDULER_PRINCIPAL, ScheduleSpec, ScheduledRunStatus, ScheduledTaskDraft,
    ScheduledTaskFallbackTarget, ScheduledTaskFallbackTrigger, ScheduledTaskRecord,
    ScheduledTaskRunRecord, ScheduledTaskSyncReport, SystemOsSchedulerDriver,
    compute_next_run_at_ms, derive_scheduled_task_name_from_prompt, local_tz_offset_minutes_at,
    parse_fallback_target_cli_spec, rearm_triggered_task_with_driver,
    reconcile_os_scheduler_bidirectional, validate_schedule_spec_for_save,
};
use crate::store::ThreadCreationMeta;

use super::*;

/// In-memory execution fallback state tracked for an active scheduled task run (`WO-223`).
#[derive(Debug, Clone)]
pub(super) struct ActiveScheduledRunFallback {
    pub run_id: String,
    pub task_id: String,
    pub workspace_id: String,
    pub task_name: String,
    pub prompt: String,
    pub primary_harness: HarnessKind,
    pub permission_mode: Option<String>,
    pub creation_origin: ThreadCreationOrigin,
    pub candidates: Vec<ScheduledTaskFallbackTarget>,
    pub triggers: Vec<ScheduledTaskFallbackTrigger>,
    pub current_index: usize,
    pub trail: Vec<String>,
}

fn format_candidate_ref(target: &ScheduledTaskFallbackTarget) -> String {
    let model = target
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default");
    format!("{}/{model}", target.harness.code())
}

fn format_fallback_hop(
    from: &ScheduledTaskFallbackTarget,
    to: &ScheduledTaskFallbackTarget,
) -> String {
    format!(
        "fallback: {} -> {}",
        format_candidate_ref(from),
        format_candidate_ref(to)
    )
}

fn effective_permission_for_candidate(
    permission_mode: Option<&str>,
    primary_harness: HarnessKind,
    candidate_harness: HarnessKind,
) -> Option<String> {
    let perm = permission_mode.map(str::trim).filter(|s| !s.is_empty())?;
    if candidate_harness == primary_harness {
        return Some(perm.to_string());
    }
    let lower = perm.to_ascii_lowercase();
    match candidate_harness {
        HarnessKind::Codex if lower.starts_with("codex-") => Some(perm.to_string()),
        HarnessKind::Agy
            if matches!(
                lower.as_str(),
                "default" | "plan" | "accept-edits" | "dangerously-skip-permissions"
            ) =>
        {
            Some(perm.to_string())
        }
        _ => None,
    }
}

/// Classifies a scheduled run failure into a [`ScheduledTaskFallbackTrigger`] when the error is
/// eligible for automatic model/engine fallback (`WO-223`).
///
/// Explicitly returns `None` for user cancellations, auth/permission errors, policy rejections,
/// context-window rejections, and ordinary non-trigger application errors so fallback never fires
/// blindly.
pub(crate) fn classify_scheduled_fallback_trigger(
    outcome: WatchTerminalOutcome,
    reason: Option<&str>,
) -> Option<ScheduledTaskFallbackTrigger> {
    if matches!(
        outcome,
        WatchTerminalOutcome::Succeeded | WatchTerminalOutcome::Cancelled
    ) {
        return None;
    }
    let raw = reason.unwrap_or_default().trim();
    let lower = raw.to_ascii_lowercase();

    let non_fallback_needles = [
        "cancelled",
        "canceled",
        "已取消",
        "主动中止",
        "content_policy",
        "content policy",
        "policy_violation",
        "context_length_exceeded",
        "context length exceeded",
        "context_window",
        "maximum context length",
        "invalid_api_key",
        "unauthorized",
        "authentication",
        "permission_denied",
        "forbidden",
        "401",
        "403",
        "prompt 不能为空",
    ];
    if non_fallback_needles.iter().any(|n| lower.contains(n)) {
        return None;
    }

    let quota_needles = [
        "quota_exhausted",
        "quota exhausted",
        "quota exceeded",
        "quota reached",
        "insufficient_quota",
        "resource_exhausted",
        "usage limit",
        "usagelimitexceeded",
        "billing hard limit",
        "credit balance",
        "配额耗尽",
        "额度已用尽",
        "余额不足",
    ];
    if quota_needles.iter().any(|n| lower.contains(n)) {
        return Some(ScheduledTaskFallbackTrigger::QuotaExhausted);
    }

    let rate_limit_needles = [
        "rate_limit",
        "rate limit",
        "ratelimit",
        "too many requests",
        "http 429",
        "status 429",
        "code 429",
        "429 ",
        " 429",
        "限流",
        "请求过于频繁",
        "throttl",
    ];
    if lower == "429" || rate_limit_needles.iter().any(|n| lower.contains(n)) {
        return Some(ScheduledTaskFallbackTrigger::RateLimit);
    }

    if outcome == WatchTerminalOutcome::TimedOut {
        return Some(ScheduledTaskFallbackTrigger::StartupTimeout);
    }
    let timeout_needles = [
        "startup timeout",
        "startup_timeout",
        "initialize timeout",
        "timed out",
        "timeout",
        "启动超时",
        "连接超时",
        "初始化超时",
        "超时",
    ];
    if timeout_needles.iter().any(|n| lower.contains(n)) {
        return Some(ScheduledTaskFallbackTrigger::StartupTimeout);
    }

    let unavailable_needles = [
        "unavailable",
        "service unavailable",
        "503",
        "502",
        "504",
        "bad gateway",
        "gateway timeout",
        "overloaded",
        "binary missing",
        "not installed",
        "executable not found",
        "program not found",
        "failed to spawn",
        "cannot find the file",
        "os error 2",
        "os error 3",
        "enoent",
        "model_not_found",
        "model not found",
        "不在当前可用模型目录",
        "适配器未启用",
        "不可用",
        "未找到可执行文件",
        "connection refused",
        "connection reset",
        "broken pipe",
        "unexpected eof",
    ];
    if unavailable_needles.iter().any(|n| lower.contains(n)) {
        return Some(ScheduledTaskFallbackTrigger::Unavailable);
    }

    None
}

fn parse_fallback_targets_json(
    value: &serde_json::Value,
) -> Result<Vec<ScheduledTaskFallbackTarget>, String> {
    let Some(arr) = value.as_array() else {
        return Err("'fallback_models' must be a JSON array".into());
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        if let Some(spec) = entry.as_str() {
            out.push(parse_fallback_target_cli_spec(spec)?);
        } else {
            let target: ScheduledTaskFallbackTarget = serde_json::from_value(entry.clone())
                .map_err(|err| format!("invalid fallback_models entry: {err}"))?;
            out.push(target.normalized());
        }
    }
    Ok(out)
}

fn parse_fallback_triggers_json(
    value: &serde_json::Value,
) -> Result<Vec<ScheduledTaskFallbackTrigger>, String> {
    let Some(arr) = value.as_array() else {
        return Err("'fallback_triggers' must be a JSON array".into());
    };
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(code) = entry.as_str() else {
            return Err("each fallback_triggers entry must be a string".into());
        };
        let trigger = ScheduledTaskFallbackTrigger::from_code(code).ok_or_else(|| {
            format!(
                "invalid fallback trigger '{code}' (expected rate_limit, quota_exhausted, unavailable, startup_timeout)"
            )
        })?;
        if !out.contains(&trigger) {
            out.push(trigger);
        }
    }
    Ok(out)
}

impl CoreWorker {
    fn os_scheduler_driver(&self) -> Box<dyn OsSchedulerDriver> {
        if self.enable_os_scheduler_sync {
            Box::new(SystemOsSchedulerDriver)
        } else {
            Box::new(NoopOsSchedulerDriver)
        }
    }

    fn has_any_harness_factory(&self) -> bool {
        self.codex_factory.is_some() || self.pi_factory.is_some() || self.agy_factory.is_some()
    }

    fn build_os_scheduler_context(&self, now: i64) -> Option<OsSchedulerContext> {
        let db_path = self.db_file_path.clone()?;
        let cli_path = discover_workbench_cli_binary().unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from("p4d-cli.exe")
            } else {
                PathBuf::from("p4d-cli")
            }
        });
        Some(OsSchedulerContext::for_db(cli_path, db_path, now))
    }

    pub(super) fn emit_all_scheduled_tasks(&self) {
        if let Ok(tasks) = self.db.list_scheduled_tasks() {
            self.emit(CoreEvent::ScheduledTasksUpdated { tasks });
        }
    }

    fn emit_scheduled_task_runs(&self, task_id: &str, limit: usize) {
        if let Ok(runs) = self.db.list_scheduled_task_runs(task_id, limit) {
            self.emit(CoreEvent::ScheduledTaskRunsUpdated {
                task_id: task_id.to_string(),
                runs,
            });
        }
    }

    fn sync_single_task_with_os(&mut self, task_id: &str, now: i64) {
        let Ok(Some(task)) = self.db.get_scheduled_task(task_id) else {
            return;
        };
        let driver = self.os_scheduler_driver();
        let backend = driver.kind();
        let Some(ctx) = self.build_os_scheduler_context(now) else {
            let sync_state = if task.enabled {
                OsSyncState::Pending
            } else {
                OsSyncState::Disabled
            };
            let _ = self.db.update_scheduled_task_os_sync(
                &task.id,
                backend,
                None,
                sync_state,
                None,
                now,
            );
            return;
        };

        if !task.enabled {
            match driver.remove(&task.id, task.os_scheduler_task_id.as_deref(), &ctx) {
                Ok(()) => {
                    let _ = self.db.update_scheduled_task_os_sync(
                        &task.id,
                        backend,
                        None,
                        OsSyncState::Disabled,
                        None,
                        now,
                    );
                }
                Err(err) => {
                    let _ = self.db.update_scheduled_task_os_sync(
                        &task.id,
                        backend,
                        task.os_scheduler_task_id.as_deref(),
                        OsSyncState::Error,
                        Some(&err),
                        now,
                    );
                }
            }
            return;
        }

        match driver.register_or_update(&task, &ctx) {
            Ok(os_task_id) => {
                let _ = self.db.update_scheduled_task_os_sync(
                    &task.id,
                    backend,
                    Some(&os_task_id),
                    OsSyncState::Synced,
                    None,
                    now,
                );
            }
            Err(err) => {
                let _ = self.db.update_scheduled_task_os_sync(
                    &task.id,
                    backend,
                    task.os_scheduler_task_id.as_deref(),
                    OsSyncState::Error,
                    Some(&err),
                    now,
                );
            }
        }
    }

    fn rearm_task_in_os_if_needed(&mut self, task_id: &str, now: i64) {
        if !self.enable_os_scheduler_sync {
            return;
        }
        let Some(ctx) = self.build_os_scheduler_context(now) else {
            return;
        };
        let driver = self.os_scheduler_driver();
        let _ = rearm_triggered_task_with_driver(&mut self.db, driver.as_ref(), &ctx, task_id, now);
    }

    pub(super) fn sync_scheduled_tasks_with_os(&mut self, now: i64) -> ScheduledTaskSyncReport {
        let driver = self.os_scheduler_driver();
        let report = if let Some(ctx) = self.build_os_scheduler_context(now) {
            reconcile_os_scheduler_bidirectional(&mut self.db, driver.as_ref(), &ctx, now)
        } else {
            ScheduledTaskSyncReport {
                backend: OsSchedulerKind::None,
                ..Default::default()
            }
        };
        self.emit_all_scheduled_tasks();
        self.emit(CoreEvent::ScheduledTaskSyncCompleted {
            report: report.clone(),
        });
        report
    }

    pub(super) fn handle_upsert_scheduled_task(
        &mut self,
        draft: ScheduledTaskDraft,
        run_immediately: bool,
        now: i64,
    ) -> Result<ScheduledTaskRecord, String> {
        let clean = draft.normalized()?;
        let tz = local_tz_offset_minutes_at(now);
        if clean.enabled || matches!(clean.spec, ScheduleSpec::Cron { .. }) {
            validate_schedule_spec_for_save(&clean.spec, now, tz)?;
        }

        let task = self
            .db
            .upsert_scheduled_task(&clean, now)
            .map_err(|err| err.to_string())?;
        self.sync_single_task_with_os(&task.id, now);

        let (triggered_run, trigger_error) = if run_immediately {
            match self.trigger_scheduled_task(&task.id, "manual", None, true, now) {
                Ok(run) => (Some(run), None),
                Err(err) => (None, Some(err)),
            }
        } else {
            (None, None)
        };

        let latest_task = self
            .db
            .get_scheduled_task(&task.id)
            .map_err(|err| err.to_string())?
            .unwrap_or(task);

        self.emit_all_scheduled_tasks();
        self.emit_scheduled_task_runs(&latest_task.id, 12);
        self.emit(CoreEvent::ScheduledTaskUpserted {
            task: latest_task.clone(),
            triggered_run,
            trigger_error,
        });
        Ok(latest_task)
    }

    pub(super) fn handle_set_scheduled_task_enabled(
        &mut self,
        task_id: &str,
        enabled: bool,
        now: i64,
    ) -> Result<ScheduledTaskRecord, String> {
        let existing = self
            .db
            .get_scheduled_task(task_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("未找到定时任务 '{task_id}'"))?;
        let tz = local_tz_offset_minutes_at(now);
        if enabled {
            validate_schedule_spec_for_save(&existing.spec, now, tz)?;
        }
        let next_run = if enabled {
            compute_next_run_at_ms(&existing.spec, now, existing.last_run_at_ms, tz)
        } else {
            None
        };
        let _ = self
            .db
            .set_scheduled_task_enabled(task_id, enabled, next_run, now)
            .map_err(|err| err.to_string())?;
        self.sync_single_task_with_os(task_id, now);
        self.emit_all_scheduled_tasks();
        self.db
            .get_scheduled_task(task_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("未找到定时任务 '{task_id}'"))
    }

    pub(super) fn handle_delete_scheduled_task(
        &mut self,
        task_id: &str,
        now: i64,
    ) -> Result<Option<ScheduledTaskRecord>, String> {
        let deleted = self
            .db
            .delete_scheduled_task(task_id)
            .map_err(|err| err.to_string())?;
        if let Some(ref prev) = deleted
            && let Some(ctx) = self.build_os_scheduler_context(now)
        {
            let driver = self.os_scheduler_driver();
            let _ = driver.remove(&prev.id, prev.os_scheduler_task_id.as_deref(), &ctx);
        }
        self.emit_all_scheduled_tasks();
        Ok(deleted)
    }

    pub(super) fn handle_load_scheduled_task_runs(&self, task_id: &str, limit: usize) {
        self.emit_scheduled_task_runs(task_id, limit);
    }

    /// Triggers a scheduled task execution, creating a dedicated provenance-tagged thread
    /// (`ScheduledOnce` / `ScheduledRepeat`, `automation_id`, `automation_run_id`) and
    /// dispatching it through the ordered `[primary] + fallback_models` queue without disturbing
    /// user focus or drafts (`WO-159`/`WO-223`).
    pub(super) fn trigger_scheduled_task(
        &mut self,
        task_id: &str,
        trigger_source: &str,
        requested_run_id: Option<&str>,
        force: bool,
        now: i64,
    ) -> Result<ScheduledTaskRunRecord, String> {
        let task = self
            .db
            .get_scheduled_task(task_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("未找到定时任务 '{task_id}'"))?;
        if !task.enabled && !force {
            return Err(format!("定时任务「{}」当前已暂停，已跳过触发", task.name));
        }

        let run_id = requested_run_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.next_notice_id("srun"));
        let tz = local_tz_offset_minutes_at(now);
        let next_run = if task.enabled && !task.spec.is_one_shot() {
            compute_next_run_at_ms(&task.spec, now, Some(now), tz)
        } else {
            None
        };

        let candidates = task.execution_candidates();
        let triggers = task.effective_fallback_triggers();
        let any_factory = self.has_any_harness_factory();
        let mut start_idx = 0usize;
        let mut trail: Vec<String> = Vec::new();

        if any_factory {
            while start_idx < candidates.len()
                && !self.has_harness_factory(candidates[start_idx].harness)
            {
                let missing = &candidates[start_idx];
                if triggers.contains(&ScheduledTaskFallbackTrigger::Unavailable)
                    && start_idx + 1 < candidates.len()
                {
                    let next_cand = &candidates[start_idx + 1];
                    let hop = format_fallback_hop(missing, next_cand);
                    trail.push(hop.clone());
                    let _ = self.db.append_journal_event(
                        None,
                        "schedule.fallback.switched",
                        &serde_json::json!({
                            "task_id": task.id,
                            "run_id": run_id,
                            "from": format_candidate_ref(missing),
                            "to": format_candidate_ref(next_cand),
                            "trigger": ScheduledTaskFallbackTrigger::Unavailable.code(),
                            "reason": format!("harness '{}' factory unavailable", missing.harness.code()),
                            "hop": hop,
                        })
                        .to_string(),
                        now,
                    );
                    start_idx += 1;
                } else {
                    let base_err = format!(
                        "定时任务主/备执行引擎 '{}' 不可用（未配置或缺少可执行文件）",
                        missing.harness.code()
                    );
                    let err_msg = if trail.is_empty() {
                        base_err
                    } else {
                        format!("{base_err}（{}）", trail.join("；"))
                    };
                    let _ = self.db.record_scheduled_task_run_started(
                        &task.id,
                        &run_id,
                        None,
                        trigger_source,
                        next_run,
                        now,
                    );
                    let _ = self.db.finish_scheduled_task_run(
                        &run_id,
                        ScheduledRunStatus::Failed,
                        Some(&err_msg),
                        None,
                        next_run,
                        now,
                    );
                    let _ = self.db.append_journal_event(
                        None,
                        "schedule.fallback.exhausted",
                        &serde_json::json!({
                            "task_id": task.id,
                            "run_id": run_id,
                            "trail": trail,
                            "error": err_msg,
                        })
                        .to_string(),
                        now,
                    );
                    self.emit_all_scheduled_tasks();
                    self.emit_scheduled_task_runs(&task.id, 12);
                    return self
                        .db
                        .get_scheduled_task_run(&run_id)
                        .map_err(|err| err.to_string())?
                        .ok_or(err_msg);
                }
            }
        }

        let initial_target = candidates[start_idx].clone();
        let origin = SubmitOrigin::ScheduledTask {
            task_id: task.id.clone(),
            run_id: run_id.clone(),
        };
        let creation_meta = ThreadCreationMeta::automation(
            task.spec.creation_origin(),
            Some(task.id.clone()),
            Some(run_id.clone()),
        );
        let (mut thread, user_item, created_new_thread) = match self
            .db
            .submit_prompt_with_creation_meta(
                &task.workspace_id,
                None,
                &task.prompt,
                initial_target.harness,
                initial_target.model_id.as_deref(),
                initial_target.thinking_level,
                &origin,
                Some(&creation_meta),
                &[],
                &[],
                &[],
                now,
            ) {
            Ok(res) => res,
            Err(err) => {
                let err_msg = format!("创建定时执行会话失败：{err}");
                let _ = self.db.record_scheduled_task_run_started(
                    &task.id,
                    &run_id,
                    None,
                    trigger_source,
                    next_run,
                    now,
                );
                let _ = self.db.finish_scheduled_task_run(
                    &run_id,
                    ScheduledRunStatus::Failed,
                    Some(&err_msg),
                    None,
                    next_run,
                    now,
                );
                self.emit_all_scheduled_tasks();
                self.emit_scheduled_task_runs(&task.id, 12);
                return Err(err_msg);
            }
        };

        let run_title = if start_idx == 0 {
            format!("{} · 定时执行", task.name)
        } else {
            format!("{} · 定时回退执行", task.name)
        };
        if self
            .db
            .update_thread_title(&thread.id, &run_title, now)
            .unwrap_or(false)
        {
            thread.title = run_title;
        }
        if let Some(perm) = effective_permission_for_candidate(
            task.permission_mode.as_deref(),
            task.harness,
            initial_target.harness,
        ) {
            let _ = self
                .db
                .update_thread_permission_mode(&thread.id, Some(&perm), now);
            thread.permission_mode = Some(perm);
        }

        let run_record = self
            .db
            .record_scheduled_task_run_started(
                &task.id,
                &run_id,
                Some(&thread.id),
                trigger_source,
                next_run,
                now,
            )
            .map_err(|err| err.to_string())?;

        if !trail.is_empty() {
            self.persist_and_emit_notice(
                &thread.id,
                "sched-fb",
                format!("定时任务已自动回退启动（{}）", trail.join("；")),
                now,
            );
        }

        // P1-1: Immediately re-arm OS scheduler for specs that use a single next-occurrence
        // trigger (e.g. dense Windows Cron or non-dividing Linux crontab intervals) so the next
        // firing is armed even if the current run takes a long time or fails.
        self.rearm_task_in_os_if_needed(&task.id, now);

        self.emit(CoreEvent::PromptSubmitted {
            thread: thread.clone(),
            user_item,
            created_new_thread,
            origin,
        });
        self.emit_all_scheduled_tasks();
        self.emit_scheduled_task_runs(&task.id, 12);

        let fallback_state = ActiveScheduledRunFallback {
            run_id: run_id.clone(),
            task_id: task.id.clone(),
            workspace_id: task.workspace_id.clone(),
            task_name: task.name.clone(),
            prompt: task.prompt.clone(),
            primary_harness: task.harness,
            permission_mode: task.permission_mode.clone(),
            creation_origin: task.spec.creation_origin(),
            candidates,
            triggers,
            current_index: start_idx,
            trail,
        };
        self.active_scheduled_runs_by_thread
            .insert(thread.id.clone(), fallback_state);

        if self.has_harness_factory(initial_target.harness) {
            self.enqueue_and_dispatch_prompt(
                thread,
                task.prompt,
                initial_target.model_id,
                initial_target.thinking_level,
                now,
            );
        }

        Ok(self
            .db
            .get_scheduled_task_run(&run_id)
            .ok()
            .flatten()
            .unwrap_or(run_record))
    }

    /// Attempts to advance a failed scheduled run attempt to the next available fallback candidate.
    ///
    /// Returns `Ok(true)` when a fallback attempt was launched (caller must NOT mark the run as
    /// failed yet), `Ok(false)` when no fallback applies (caller should finalize failure, optionally
    /// appending any prior fallback trail).
    fn try_advance_scheduled_run_fallback(
        &mut self,
        failed_thread_id: &str,
        outcome: WatchTerminalOutcome,
        reason: Option<&str>,
        fb: &mut ActiveScheduledRunFallback,
        now: i64,
    ) -> bool {
        let Some(matched_trigger) = classify_scheduled_fallback_trigger(outcome, reason) else {
            let _ = self.db.append_journal_event(
                Some(failed_thread_id),
                "schedule.fallback.skipped",
                &serde_json::json!({
                    "task_id": fb.task_id,
                    "run_id": fb.run_id,
                    "reason": reason,
                    "detail": "error_not_eligible_for_fallback",
                })
                .to_string(),
                now,
            );
            return false;
        };
        if !fb.triggers.contains(&matched_trigger) {
            let _ = self.db.append_journal_event(
                Some(failed_thread_id),
                "schedule.fallback.skipped",
                &serde_json::json!({
                    "task_id": fb.task_id,
                    "run_id": fb.run_id,
                    "trigger": matched_trigger.code(),
                    "configured_triggers": fb.triggers,
                    "reason": reason,
                    "detail": "trigger_not_enabled",
                })
                .to_string(),
                now,
            );
            return false;
        }
        if fb.current_index + 1 >= fb.candidates.len() {
            return false;
        }

        let any_factory = self.has_any_harness_factory();
        let mut next_idx = fb.current_index + 1;
        let prev_target = fb.candidates[fb.current_index].clone();

        // Advance past candidates whose harness factory is unavailable (only if Unavailable trigger is allowed).
        while next_idx < fb.candidates.len()
            && any_factory
            && !self.has_harness_factory(fb.candidates[next_idx].harness)
        {
            if fb
                .triggers
                .contains(&ScheduledTaskFallbackTrigger::Unavailable)
                && next_idx + 1 < fb.candidates.len()
            {
                let skipped_from = &fb.candidates[next_idx];
                let skipped_to = &fb.candidates[next_idx + 1];
                let hop = format_fallback_hop(skipped_from, skipped_to);
                fb.trail.push(hop);
                next_idx += 1;
            } else {
                let hop = format_fallback_hop(&prev_target, &fb.candidates[next_idx]);
                fb.trail.push(hop);
                return false;
            }
        }
        if next_idx >= fb.candidates.len() {
            return false;
        }

        let next_target = fb.candidates[next_idx].clone();
        let hop = format_fallback_hop(&prev_target, &next_target);
        fb.trail.push(hop.clone());
        fb.current_index = next_idx;

        let _ = self.db.append_journal_event(
            Some(failed_thread_id),
            "schedule.fallback.switched",
            &serde_json::json!({
                "task_id": fb.task_id,
                "run_id": fb.run_id,
                "from": format_candidate_ref(&prev_target),
                "to": format_candidate_ref(&next_target),
                "trigger": matched_trigger.code(),
                "reason": reason,
                "hop": hop,
            })
            .to_string(),
            now,
        );
        self.persist_and_emit_notice(
            failed_thread_id,
            "sched-fb-switch",
            format!(
                "触发模型回退（{}）：自动切换至 {} 重试（{}）",
                matched_trigger.label_zh(),
                format_candidate_ref(&next_target),
                hop
            ),
            now,
        );

        let origin = SubmitOrigin::ScheduledTask {
            task_id: fb.task_id.clone(),
            run_id: fb.run_id.clone(),
        };
        // Suffix automation_run_id per fallback attempt to satisfy the unique index
        // `(project_id, automation_id, automation_run_id)` while preserving task linkage.
        let creation_meta = ThreadCreationMeta::automation(
            fb.creation_origin,
            Some(fb.task_id.clone()),
            Some(format!("{}-fb{next_idx}", fb.run_id)),
        );
        let Ok((mut next_thread, user_item, created_new_thread)) =
            self.db.submit_prompt_with_creation_meta(
                &fb.workspace_id,
                None,
                &fb.prompt,
                next_target.harness,
                next_target.model_id.as_deref(),
                next_target.thinking_level,
                &origin,
                Some(&creation_meta),
                &[],
                &[],
                &[],
                now,
            )
        else {
            return false;
        };

        let fb_title = format!("{} · 定时回退 #{}", fb.task_name, next_idx);
        if self
            .db
            .update_thread_title(&next_thread.id, &fb_title, now)
            .unwrap_or(false)
        {
            next_thread.title = fb_title;
        }
        if let Some(perm) = effective_permission_for_candidate(
            fb.permission_mode.as_deref(),
            fb.primary_harness,
            next_target.harness,
        ) {
            let _ = self
                .db
                .update_thread_permission_mode(&next_thread.id, Some(&perm), now);
            next_thread.permission_mode = Some(perm);
        }

        let _ = self.db.update_scheduled_task_run_thread(
            &fb.run_id,
            &fb.task_id,
            &next_thread.id,
            now,
        );
        self.persist_and_emit_notice(
            &next_thread.id,
            "sched-fb-start",
            format!("已由主模型回退至此会话继续执行（{}）", hop),
            now,
        );

        self.emit(CoreEvent::PromptSubmitted {
            thread: next_thread.clone(),
            user_item,
            created_new_thread,
            origin,
        });
        self.emit_all_scheduled_tasks();
        self.emit_scheduled_task_runs(&fb.task_id, 12);

        self.active_scheduled_runs_by_thread
            .insert(next_thread.id.clone(), fb.clone());

        if self.has_harness_factory(next_target.harness) {
            self.enqueue_and_dispatch_prompt(
                next_thread,
                fb.prompt.clone(),
                next_target.model_id,
                next_target.thinking_level,
                now,
            );
        }

        true
    }

    /// Settles an active scheduled task run when its execution thread reaches a terminal state
    /// (`Succeeded` / `Failed` / `Cancelled`), seamlessly invoking model fallback when a failure
    /// matches `fallback_triggers` and remaining candidates exist (`WO-159`/`WO-223`).
    pub(super) fn settle_scheduled_task_run_for_thread(
        &mut self,
        thread_id: &str,
        outcome: WatchTerminalOutcome,
        reason: Option<&str>,
        now: i64,
    ) {
        let mut active_fb = self.active_scheduled_runs_by_thread.remove(thread_id);
        let Ok(Some(running)) = self.db.find_running_scheduled_run_by_thread(thread_id) else {
            return;
        };

        if matches!(
            outcome,
            WatchTerminalOutcome::Failed
                | WatchTerminalOutcome::Interrupted
                | WatchTerminalOutcome::TimedOut
        ) && let Some(ref mut fb) = active_fb
            && self.try_advance_scheduled_run_fallback(thread_id, outcome, reason, fb, now)
        {
            return;
        }

        let status = match outcome {
            WatchTerminalOutcome::Succeeded => ScheduledRunStatus::Succeeded,
            WatchTerminalOutcome::Failed
            | WatchTerminalOutcome::Interrupted
            | WatchTerminalOutcome::TimedOut => ScheduledRunStatus::Failed,
            WatchTerminalOutcome::Cancelled => ScheduledRunStatus::Cancelled,
        };
        let base_result_summary = if status == ScheduledRunStatus::Succeeded {
            self.db
                .read_thread_result(thread_id, 240)
                .ok()
                .and_then(|v| v.result)
                .map(|r| crate::model::compact_single_line(&r.content, 160))
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let fallback_trail = active_fb
            .as_ref()
            .filter(|fb| !fb.trail.is_empty())
            .map(|fb| fb.trail.join("；"));
        let result_summary = if status == ScheduledRunStatus::Succeeded {
            match (fallback_trail.as_deref(), base_result_summary) {
                (Some(trail), Some(summary)) => Some(format!("[{trail}] {summary}")),
                (Some(trail), None) => Some(trail.to_string()),
                (None, summary) => summary,
            }
        } else {
            None
        };
        if status == ScheduledRunStatus::Succeeded
            && let Some(ref fb) = active_fb
            && !fb.trail.is_empty()
        {
            let _ = self.db.append_journal_event(
                Some(thread_id),
                "schedule.fallback.succeeded",
                &serde_json::json!({
                    "task_id": fb.task_id,
                    "run_id": fb.run_id,
                    "final_target": format_candidate_ref(&fb.candidates[fb.current_index]),
                    "trail": fb.trail,
                })
                .to_string(),
                now,
            );
        }

        let error_summary = match status {
            ScheduledRunStatus::Failed => {
                let default_msg = match outcome {
                    WatchTerminalOutcome::TimedOut => "定时任务执行超时，请查看会话日志",
                    WatchTerminalOutcome::Interrupted => "定时任务执行意外中断，请查看会话日志",
                    _ => "定时任务执行失败，请查看会话日志",
                };
                let base = reason
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_msg);
                let full = match fallback_trail.as_deref() {
                    Some(trail) => format!("{base}（已尝试回退：{trail}）"),
                    None => base.to_string(),
                };
                if let Some(ref fb) = active_fb
                    && !fb.trail.is_empty()
                {
                    let _ = self.db.append_journal_event(
                        Some(thread_id),
                        "schedule.fallback.exhausted",
                        &serde_json::json!({
                            "task_id": fb.task_id,
                            "run_id": fb.run_id,
                            "trail": fb.trail,
                            "error": full,
                        })
                        .to_string(),
                        now,
                    );
                }
                Some(full)
            }
            ScheduledRunStatus::Cancelled => Some(
                reason
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("定时任务执行已取消")
                    .to_string(),
            ),
            ScheduledRunStatus::Succeeded | ScheduledRunStatus::Running => None,
        };

        let tz = local_tz_offset_minutes_at(now);
        let task_opt = self.db.get_scheduled_task(&running.task_id).ok().flatten();
        let is_one_shot = task_opt.as_ref().is_some_and(|t| t.spec.is_one_shot());
        let next_run = task_opt.as_ref().and_then(|task| {
            if !task.enabled || task.spec.is_one_shot() {
                None
            } else {
                compute_next_run_at_ms(&task.spec, now, Some(running.started_at_ms), tz)
            }
        });

        let finished = self.db.finish_scheduled_task_run(
            &running.run_id,
            status,
            error_summary.as_deref(),
            result_summary.as_deref(),
            next_run,
            now,
        );
        if let Ok(Some((task, _))) = finished {
            if is_one_shot && task.enabled {
                let _ = self.db.set_scheduled_task_enabled(&task.id, false, None, now);
                if self.enable_os_scheduler_sync {
                    self.sync_single_task_with_os(&task.id, now);
                }
            } else {
                self.rearm_task_in_os_if_needed(&task.id, now);
            }
            self.emit_all_scheduled_tasks();
            self.emit_scheduled_task_runs(&task.id, 12);
        }
    }

    fn resolve_schedule_workspace_for_control(
        &mut self,
        raw: &str,
        now: i64,
    ) -> Result<String, SessionToolReply> {
        match self.db.resolve_or_open_schedule_workspace(raw, now) {
            Ok((project, created_new)) => {
                if created_new && let Ok(projects) = self.db.list_projects(now) {
                    self.emit(CoreEvent::WorkspaceOpened {
                        project: project.clone(),
                        projects,
                    });
                }
                Ok(project.id)
            }
            Err(StoreError::NotFound(msg)) => Err(SessionToolReply::err(
                404,
                serde_json::json!({
                    "ok": false,
                    "status_code": 404,
                    "error": "workspace_not_found",
                    "message": msg,
                }),
            )),
            Err(err) => Err(SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "invalid_workspace",
                    "message": err.to_string(),
                }),
            )),
        }
    }

    /// Handles local Named Pipe / Unix socket `schedule_*` control calls invoked by `p4d-cli`.
    ///
    /// Security boundary (`WO-159`/`WO-223`):
    /// - `ScheduleTrigger` (OS scheduler firing path) strictly requires [`SYSTEM_SCHEDULER_PRINCIPAL`].
    /// - Interactive management commands (`create` / `update` / `enable` / `disable` / `delete` /
    ///   `run` / `list` / `status` / `sync`) accept either [`SYSTEM_SCHEDULER_PRINCIPAL`] or a
    ///   verified non-archived local session whose bearer principal matches `{harness}:{thread_id}`.
    /// - Unverified, spoofed, or archived callers are rejected with HTTP 403.
    pub(super) fn handle_schedule_control_tool(
        &mut self,
        caller_thread_id: &str,
        harness: HarnessKind,
        caller_principal: &str,
        command: SessionControlCommand,
        arguments: &serde_json::Value,
        now: i64,
    ) -> SessionToolReply {
        let is_system = caller_principal == SYSTEM_SCHEDULER_PRINCIPAL;
        let caller_meta = if !is_system
            && caller_principal == format!("{}:{caller_thread_id}", harness.code())
            && self
                .db
                .get_thread_archived_at_ms(caller_thread_id)
                .ok()
                .flatten()
                .is_none()
        {
            self.db.get_thread_metadata(caller_thread_id, now).ok().flatten()
        } else {
            None
        };
        let is_verified_local_session = caller_meta.is_some();

        if command == SessionControlCommand::ScheduleTrigger {
            if !is_system {
                return SessionToolReply::err(
                    403,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 403,
                        "error": "forbidden",
                        "message": "schedule_trigger requires the system scheduler endpoint token",
                    }),
                );
            }
        } else if !is_system && !is_verified_local_session {
            return SessionToolReply::err(
                403,
                serde_json::json!({
                    "ok": false,
                    "status_code": 403,
                    "error": "forbidden",
                    "message": "schedule control commands require an authenticated local session or system scheduler token",
                }),
            );
        }

        let require_task_id = |cmd_label: &str| -> Result<String, SessionToolReply> {
            arguments
                .get("task_id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": format!("{cmd_label} requires non-empty 'task_id'"),
                        }),
                    )
                })
        };

        let reply = match command {
            SessionControlCommand::ScheduleTrigger => {
                let task_id = match require_task_id("schedule_trigger") {
                    Ok(id) => id,
                    Err(err_reply) => return err_reply,
                };
                let run_id = arguments
                    .get("run_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let trigger_source = arguments
                    .get("trigger_source")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("os_scheduler");
                let force = arguments
                    .get("force")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                match self.trigger_scheduled_task(&task_id, trigger_source, run_id, force, now) {
                    Ok(run) => SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "mode": "live_desktop",
                        "run": run,
                    })),
                    Err(msg) => SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "schedule_trigger_failed",
                            "message": msg,
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleCreate => {
                let Some(prompt) = arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "schedule_create requires non-empty 'prompt'",
                        }),
                    );
                };
                let workspace_id = match arguments
                    .get("workspace")
                    .or_else(|| arguments.get("workspace_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw_ws) => match self.resolve_schedule_workspace_for_control(raw_ws, now) {
                        Ok(id) => id,
                        Err(err_reply) => return err_reply,
                    },
                    None => match caller_meta.as_ref() {
                        Some(meta) => meta.workspace_id.clone(),
                        None => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_arguments",
                                    "message": "schedule_create requires 'workspace'",
                                }),
                            );
                        }
                    },
                };
                let Some(spec_val) = arguments.get("spec") else {
                    return SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "invalid_arguments",
                            "message": "schedule_create requires 'spec'",
                        }),
                    );
                };
                let spec: ScheduleSpec = match serde_json::from_value(spec_val.clone()) {
                    Ok(s) => s,
                    Err(err) => {
                        return SessionToolReply::err(
                            400,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": "invalid_schedule_spec",
                                "message": format!("invalid schedule spec: {err}"),
                            }),
                        );
                    }
                };
                let task_harness = match arguments
                    .get("harness")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(code) => match HarnessKind::from_code(code) {
                        Some(h) => h,
                        None => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_arguments",
                                    "message": format!("unsupported harness '{code}'"),
                                }),
                            );
                        }
                    },
                    None => HarnessKind::Codex,
                };
                let model_id = arguments
                    .get("model_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let thinking_level = match arguments
                    .get("thinking_level")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(code) => match ThinkingLevel::from_code(code) {
                        Some(lvl) => Some(lvl),
                        None => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_arguments",
                                    "message": format!("unsupported thinking_level '{code}'"),
                                }),
                            );
                        }
                    },
                    None => None,
                };
                let permission_mode = arguments
                    .get("permission_mode")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let fallback_models = match arguments.get("fallback_models") {
                    Some(v) if !v.is_null() => match parse_fallback_targets_json(v) {
                        Ok(list) => list,
                        Err(msg) => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_arguments",
                                    "message": msg,
                                }),
                            );
                        }
                    },
                    _ => Vec::new(),
                };
                let fallback_triggers = match arguments.get("fallback_triggers") {
                    Some(v) if !v.is_null() => match parse_fallback_triggers_json(v) {
                        Ok(list) => list,
                        Err(msg) => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_arguments",
                                    "message": msg,
                                }),
                            );
                        }
                    },
                    _ => Vec::new(),
                };
                let name = arguments
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| derive_scheduled_task_name_from_prompt(&prompt));
                let id = arguments
                    .get("task_id")
                    .or_else(|| arguments.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let enabled = arguments
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(true);
                let draft = ScheduledTaskDraft {
                    id,
                    workspace_id,
                    name,
                    prompt,
                    harness: task_harness,
                    model_id,
                    thinking_level,
                    permission_mode,
                    fallback_models,
                    fallback_triggers,
                    spec,
                    enabled,
                };
                match self.handle_upsert_scheduled_task(draft, false, now) {
                    Ok(task) => SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "mode": "live_desktop",
                        "task": task,
                    })),
                    Err(msg) => SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "schedule_create_failed",
                            "message": msg,
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleUpdate => {
                let task_id = match require_task_id("schedule_update") {
                    Ok(id) => id,
                    Err(err_reply) => return err_reply,
                };
                let existing = match self.db.get_scheduled_task(&task_id) {
                    Ok(Some(task)) => task,
                    Ok(None) => {
                        return SessionToolReply::err(
                            404,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 404,
                                "error": "not_found",
                                "message": format!("scheduled task '{task_id}' not found"),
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
                            }),
                        );
                    }
                };
                let workspace_id = match arguments
                    .get("workspace")
                    .or_else(|| arguments.get("workspace_id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw_ws) => match self.resolve_schedule_workspace_for_control(raw_ws, now) {
                        Ok(id) => id,
                        Err(err_reply) => return err_reply,
                    },
                    None => existing.workspace_id,
                };
                let name = arguments
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(existing.name);
                let prompt = arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(existing.prompt);
                let task_harness = match arguments
                    .get("harness")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(code) => match HarnessKind::from_code(code) {
                        Some(h) => h,
                        None => {
                            return SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "invalid_arguments",
                                    "message": format!("unsupported harness '{code}'"),
                                }),
                            );
                        }
                    },
                    None => existing.harness,
                };
                let model_id = if arguments
                    .get("clear_model")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    None
                } else if let Some(v) = arguments.get("model_id") {
                    if v.is_null() {
                        None
                    } else {
                        v.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    }
                } else {
                    existing.model_id
                };
                let thinking_level = if arguments
                    .get("clear_thinking")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    None
                } else if let Some(v) = arguments.get("thinking_level") {
                    if v.is_null() {
                        None
                    } else {
                        let code = v.as_str().unwrap_or_default().trim();
                        if code.is_empty() {
                            None
                        } else {
                            match ThinkingLevel::from_code(code) {
                                Some(lvl) => Some(lvl),
                                None => {
                                    return SessionToolReply::err(
                                        400,
                                        serde_json::json!({
                                            "ok": false,
                                            "status_code": 400,
                                            "error": "invalid_arguments",
                                            "message": format!("unsupported thinking_level '{code}'"),
                                        }),
                                    );
                                }
                            }
                        }
                    }
                } else {
                    existing.thinking_level
                };
                let permission_mode = if arguments
                    .get("clear_permission")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    None
                } else if let Some(v) = arguments.get("permission_mode") {
                    if v.is_null() {
                        None
                    } else {
                        v.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    }
                } else {
                    existing.permission_mode
                };
                let fallback_models = if arguments
                    .get("clear_fallbacks")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false)
                {
                    Vec::new()
                } else if let Some(v) = arguments.get("fallback_models") {
                    if v.is_null() {
                        existing.fallback_models
                    } else {
                        match parse_fallback_targets_json(v) {
                            Ok(list) => list,
                            Err(msg) => {
                                return SessionToolReply::err(
                                    400,
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": 400,
                                        "error": "invalid_arguments",
                                        "message": msg,
                                    }),
                                );
                            }
                        }
                    }
                } else {
                    existing.fallback_models
                };
                let fallback_triggers = if let Some(v) = arguments.get("fallback_triggers") {
                    if v.is_null() {
                        existing.fallback_triggers
                    } else {
                        match parse_fallback_triggers_json(v) {
                            Ok(list) => list,
                            Err(msg) => {
                                return SessionToolReply::err(
                                    400,
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": 400,
                                        "error": "invalid_arguments",
                                        "message": msg,
                                    }),
                                );
                            }
                        }
                    }
                } else {
                    existing.fallback_triggers
                };
                let spec = if let Some(v) = arguments.get("spec") {
                    if v.is_null() {
                        existing.spec
                    } else {
                        match serde_json::from_value::<ScheduleSpec>(v.clone()) {
                            Ok(s) => s,
                            Err(err) => {
                                return SessionToolReply::err(
                                    400,
                                    serde_json::json!({
                                        "ok": false,
                                        "status_code": 400,
                                        "error": "invalid_schedule_spec",
                                        "message": format!("invalid schedule spec: {err}"),
                                    }),
                                );
                            }
                        }
                    }
                } else {
                    existing.spec
                };
                let enabled = arguments
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(existing.enabled);

                let draft = ScheduledTaskDraft {
                    id: Some(task_id),
                    workspace_id,
                    name,
                    prompt,
                    harness: task_harness,
                    model_id,
                    thinking_level,
                    permission_mode,
                    fallback_models,
                    fallback_triggers,
                    spec,
                    enabled,
                };
                match self.handle_upsert_scheduled_task(draft, false, now) {
                    Ok(task) => SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "mode": "live_desktop",
                        "task": task,
                    })),
                    Err(msg) => SessionToolReply::err(
                        400,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 400,
                            "error": "schedule_update_failed",
                            "message": msg,
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleEnable | SessionControlCommand::ScheduleDisable => {
                let enable = command == SessionControlCommand::ScheduleEnable;
                let label = if enable {
                    "schedule_enable"
                } else {
                    "schedule_disable"
                };
                let task_id = match require_task_id(label) {
                    Ok(id) => id,
                    Err(err_reply) => return err_reply,
                };
                match self.db.get_scheduled_task(&task_id) {
                    Ok(None) => SessionToolReply::err(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 404,
                            "error": "not_found",
                            "message": format!("scheduled task '{task_id}' not found"),
                        }),
                    ),
                    Ok(Some(_)) => match self.handle_set_scheduled_task_enabled(&task_id, enable, now)
                    {
                        Ok(task) => SessionToolReply::ok(serde_json::json!({
                            "ok": true,
                            "mode": "live_desktop",
                            "task": task,
                        })),
                        Err(msg) => SessionToolReply::err(
                            400,
                            serde_json::json!({
                                "ok": false,
                                "status_code": 400,
                                "error": format!("{label}_failed"),
                                "message": msg,
                            }),
                        ),
                    },
                    Err(err) => SessionToolReply::err(
                        500,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 500,
                            "error": "store_error",
                            "message": err.to_string(),
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleDelete => {
                let task_id = match require_task_id("schedule_delete") {
                    Ok(id) => id,
                    Err(err_reply) => return err_reply,
                };
                match self.handle_delete_scheduled_task(&task_id, now) {
                    Ok(Some(deleted)) => SessionToolReply::ok(serde_json::json!({
                        "ok": true,
                        "mode": "live_desktop",
                        "deleted": deleted,
                    })),
                    Ok(None) => SessionToolReply::err(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 404,
                            "error": "not_found",
                            "message": format!("scheduled task '{task_id}' not found"),
                        }),
                    ),
                    Err(msg) => SessionToolReply::err(
                        500,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 500,
                            "error": "schedule_delete_failed",
                            "message": msg,
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleRun => {
                let task_id = match require_task_id("schedule_run") {
                    Ok(id) => id,
                    Err(err_reply) => return err_reply,
                };
                match self.db.get_scheduled_task(&task_id) {
                    Ok(None) => SessionToolReply::err(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 404,
                            "error": "not_found",
                            "message": format!("scheduled task '{task_id}' not found"),
                        }),
                    ),
                    Ok(Some(_)) => {
                        let run_id = arguments
                            .get("run_id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        match self.trigger_scheduled_task(&task_id, "cli_manual", run_id, true, now)
                        {
                            Ok(run) => SessionToolReply::ok(serde_json::json!({
                                "ok": true,
                                "mode": "live_desktop",
                                "run": run,
                            })),
                            Err(msg) => SessionToolReply::err(
                                400,
                                serde_json::json!({
                                    "ok": false,
                                    "status_code": 400,
                                    "error": "schedule_run_failed",
                                    "message": msg,
                                }),
                            ),
                        }
                    }
                    Err(err) => SessionToolReply::err(
                        500,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 500,
                            "error": "store_error",
                            "message": err.to_string(),
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleList => match self.db.list_scheduled_tasks() {
                Ok(tasks) => SessionToolReply::ok(serde_json::json!({
                    "ok": true,
                    "mode": "live_desktop",
                    "tasks": tasks,
                })),
                Err(err) => SessionToolReply::err(
                    500,
                    serde_json::json!({
                        "ok": false,
                        "status_code": 500,
                        "error": "store_error",
                        "message": err.to_string(),
                    }),
                ),
            },
            SessionControlCommand::ScheduleStatus => {
                let task_id = match require_task_id("schedule_status") {
                    Ok(id) => id,
                    Err(err_reply) => return err_reply,
                };
                match self.db.get_scheduled_task(&task_id) {
                    Ok(Some(task)) => {
                        let runs = self
                            .db
                            .list_scheduled_task_runs(&task_id, 20)
                            .unwrap_or_default();
                        SessionToolReply::ok(serde_json::json!({
                            "ok": true,
                            "mode": "live_desktop",
                            "task": task,
                            "runs": runs,
                        }))
                    }
                    Ok(None) => SessionToolReply::err(
                        404,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 404,
                            "error": "not_found",
                            "message": format!("scheduled task '{task_id}' not found"),
                        }),
                    ),
                    Err(err) => SessionToolReply::err(
                        500,
                        serde_json::json!({
                            "ok": false,
                            "status_code": 500,
                            "error": "store_error",
                            "message": err.to_string(),
                        }),
                    ),
                }
            }
            SessionControlCommand::ScheduleSync => {
                let report = self.sync_scheduled_tasks_with_os(now);
                let ok = report.errors.is_empty();
                SessionToolReply::ok(serde_json::json!({
                    "ok": ok,
                    "mode": "live_desktop",
                    "report": report,
                }))
            }
            _ => SessionToolReply::err(
                400,
                serde_json::json!({
                    "ok": false,
                    "status_code": 400,
                    "error": "unsupported_command",
                    "message": "command is not a schedule control command",
                }),
            ),
        };

        let journal_tid = (!is_system).then_some(caller_thread_id);
        let _ = self.db.append_journal_event(
            journal_tid,
            "pipe.schedule.handled",
            &serde_json::json!({
                "harness": harness.code(),
                "caller_principal": caller_principal,
                "command": command,
                "ok": reply.ok,
                "status_code": reply.status_code,
            })
            .to_string(),
            now,
        );

        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::{SYSTEM_SCHEDULER_THREAD_ID, ScheduleSpec};
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::AtomicUsize;

    fn recv_until<F, T>(handle: &CoreHandle, label: &str, mut pred: F) -> T
    where
        F: FnMut(CoreEvent) -> Option<T>,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(100))
                && let Some(found) = pred(seq.event)
            {
                return found;
            }
        }
        panic!("timed out waiting for expected CoreEvent ({label})");
    }

    /// Lightweight in-process mock Codex client over `std::io::pipe()` that immediately completes
    /// each prompt with a deterministic assistant reply.
    fn make_succeeding_codex_factory(
        reply_text: &'static str,
        call_counter: Arc<AtomicUsize>,
    ) -> CodexClientFactory {
        Arc::new(move || {
            call_counter.fetch_add(1, Ordering::SeqCst);
            let (c2s_read, c2s_write) = std::io::pipe().unwrap();
            let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut line = String::new();
                let mut seq = 0u64;
                loop {
                    line.clear();
                    if br.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                        continue;
                    };
                    let Some(method) = msg.get("method").and_then(serde_json::Value::as_str) else {
                        continue;
                    };
                    let id = msg.get("id").cloned();
                    let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                        let s = serde_json::to_string(&val).unwrap();
                        let _ = w.write_all(s.as_bytes());
                        let _ = w.write_all(b"\n");
                        let _ = w.flush();
                    };
                    match method {
                        "initialize" => send(
                            &mut s2c_write,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": {
                                    "userAgent": "mock-codex/sched-fb",
                                    "codexHome": "/tmp/codex",
                                    "platformFamily": "unix",
                                    "platformOs": "linux"
                                }
                            }),
                        ),
                        "initialized" => {}
                        "model/list" => send(
                            &mut s2c_write,
                            serde_json::json!({
                                "id": id.unwrap(),
                                "result": { "data": [], "nextCursor": null }
                            }),
                        ),
                        "thread/start" => {
                            seq += 1;
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": {
                                        "thread": { "id": format!("codex-fb-thr-{seq}") },
                                        "model": "gpt-5.3-codex",
                                        "cwd": msg["params"]["cwd"]
                                    }
                                }),
                            );
                        }
                        "turn/start" => {
                            seq += 1;
                            let tid = msg["params"]["threadId"]
                                .as_str()
                                .unwrap_or("codex-fb-thr-1")
                                .to_string();
                            let turn_id = format!("turn-fb-{seq}");
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "id": id.unwrap(),
                                    "result": { "turn": { "id": turn_id, "status": "inProgress" } }
                                }),
                            );
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "method": "turn/started",
                                    "params": { "threadId": tid, "turn": { "id": turn_id, "status": "inProgress" } }
                                }),
                            );
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "method": "item/completed",
                                    "params": {
                                        "threadId": tid,
                                        "turnId": turn_id,
                                        "item": {
                                            "type": "agentMessage",
                                            "id": format!("msg-{turn_id}"),
                                            "text": reply_text
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut s2c_write,
                                serde_json::json!({
                                    "method": "turn/completed",
                                    "params": {
                                        "threadId": tid,
                                        "turn": { "id": turn_id, "status": "completed", "durationMs": 12 }
                                    }
                                }),
                            );
                        }
                        _ => {}
                    }
                }
            });
            Ok(CodexClient::from_io(s2c_read, c2s_write, None))
        })
    }

    #[test]
    fn wo_159_core_runtime_scheduled_task_lifecycle_and_control_security() {
        // CoreRuntimeConfig::default() keeps enable_os_scheduler_sync == false (Noop driver),
        // strictly guaranteeing zero mutation to the host OS task scheduler.
        let cfg = CoreRuntimeConfig {
            enable_control_pipe: false,
            ..CoreRuntimeConfig::default()
        };
        assert!(!cfg.enable_os_scheduler_sync);
        assert!(!cfg.publish_schedule_endpoint);
        let handle = CoreRuntime::spawn_in_memory(cfg);

        handle
            .try_send(UiCommand::OpenUncategorizedWorkspace)
            .expect("open uncategorized workspace");
        let ws_id = recv_until(&handle, "WorkspaceOpened", |ev| match ev {
            CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
            _ => None,
        });

        // 1. Upsert scheduled task & verify CoreEvent::ScheduledTaskUpserted confirmation receipt
        handle
            .try_send(UiCommand::UpsertScheduledTask {
                draft: ScheduledTaskDraft {
                    id: None,
                    workspace_id: ws_id.clone(),
                    name: "每日巡检".into(),
                    prompt: "请检查工作区状态".into(),
                    harness: HarnessKind::Codex,
                    model_id: None,
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Daily { hour: 9, minute: 0 },
                    enabled: true,
                },
            })
            .expect("upsert scheduled task");
        let upserted = recv_until(&handle, "ScheduledTaskUpserted", |ev| match ev {
            CoreEvent::ScheduledTaskUpserted {
                task,
                triggered_run,
                trigger_error,
            } => Some((task, triggered_run, trigger_error)),
            _ => None,
        });
        let task_id = upserted.0.id.clone();
        assert_eq!(upserted.0.name, "每日巡检");
        assert!(upserted.0.enabled);
        assert!(upserted.0.next_run_at_ms.is_some());
        assert!(upserted.1.is_none());
        assert!(upserted.2.is_none());

        // 2. Unverified/spoofed principal MUST be rejected with 403 on ALL schedule control commands (P1-4)
        for (cmd, args) in [
            (
                SessionControlCommand::ScheduleTrigger,
                serde_json::json!({ "task_id": task_id }),
            ),
            (SessionControlCommand::ScheduleList, serde_json::json!({})),
            (
                SessionControlCommand::ScheduleStatus,
                serde_json::json!({ "task_id": task_id }),
            ),
            (
                SessionControlCommand::ScheduleDelete,
                serde_json::json!({ "task_id": task_id }),
            ),
        ] {
            let forbidden = handle
                .control()
                .call(
                    ControlRequest::ExecuteSessionTool {
                        caller_thread_id: "thr-untrusted".into(),
                        harness: HarnessKind::Codex,
                        caller_principal: "session:thr-untrusted".into(),
                        command: cmd,
                        arguments: args,
                    },
                    Duration::from_secs(3),
                )
                .expect("control call");
            match forbidden {
                ControlResponse::SessionToolResult(reply) => {
                    assert!(!reply.ok);
                    assert_eq!(reply.status_code, 403);
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }

        // System principal CAN query ScheduleList & ScheduleStatus cleanly.
        let list_ok = handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: SYSTEM_SCHEDULER_THREAD_ID.into(),
                    harness: HarnessKind::Codex,
                    caller_principal: SYSTEM_SCHEDULER_PRINCIPAL.into(),
                    command: SessionControlCommand::ScheduleList,
                    arguments: serde_json::json!({}),
                },
                Duration::from_secs(3),
            )
            .expect("system list call");
        match list_ok {
            ControlResponse::SessionToolResult(reply) => {
                assert!(reply.ok);
                assert_eq!(reply.body["tasks"].as_array().map(Vec::len), Some(1));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        let status_ok = handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: SYSTEM_SCHEDULER_THREAD_ID.into(),
                    harness: HarnessKind::Codex,
                    caller_principal: SYSTEM_SCHEDULER_PRINCIPAL.into(),
                    command: SessionControlCommand::ScheduleStatus,
                    arguments: serde_json::json!({ "task_id": task_id }),
                },
                Duration::from_secs(3),
            )
            .expect("system status call");
        match status_ok {
            ControlResponse::SessionToolResult(reply) => {
                assert!(reply.ok);
                assert_eq!(reply.body["task"]["id"].as_str(), Some(task_id.as_str()));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        // 3. System scheduler principal can trigger the task and create a linked run thread
        let triggered = handle
            .control()
            .call(
                ControlRequest::ExecuteSessionTool {
                    caller_thread_id: SYSTEM_SCHEDULER_THREAD_ID.into(),
                    harness: HarnessKind::Codex,
                    caller_principal: SYSTEM_SCHEDULER_PRINCIPAL.into(),
                    command: SessionControlCommand::ScheduleTrigger,
                    arguments: serde_json::json!({
                        "task_id": task_id,
                        "trigger_source": "os_scheduler",
                    }),
                },
                Duration::from_secs(3),
            )
            .expect("system trigger call");
        let triggered_thread_id = match triggered {
            ControlResponse::SessionToolResult(reply) => {
                assert!(reply.ok, "unexpected trigger error: {:?}", reply.body);
                assert_eq!(reply.body["mode"].as_str(), Some("live_desktop"));
                reply.body["run"]["thread_id"]
                    .as_str()
                    .expect("triggered thread_id")
                    .to_string()
            }
            other => panic!("unexpected response: {other:?}"),
        };

        // Verify PromptSubmitted carries SubmitOrigin::ScheduledTask
        let submitted_origin = recv_until(&handle, "PromptSubmitted", |ev| match ev {
            CoreEvent::PromptSubmitted { origin, .. } => Some(origin),
            _ => None,
        });
        assert_eq!(
            submitted_origin.scheduled_task_ref().map(|(tid, _)| tid),
            Some(task_id.as_str())
        );

        // Verify LoadInitialState hydrates scheduled_tasks, runs, and thread links
        handle
            .try_send(UiCommand::LoadInitialState {
                thread_page_size: 50,
            })
            .expect("load initial state");
        let snap = recv_until(&handle, "InitialStateLoaded", |ev| match ev {
            CoreEvent::InitialStateLoaded(snap) => Some(snap),
            _ => None,
        });
        assert_eq!(snap.scheduled_tasks.len(), 1);
        assert_eq!(
            snap.scheduled_thread_links
                .get(&triggered_thread_id)
                .map(String::as_str),
            Some(task_id.as_str())
        );
        assert!(
            snap.scheduled_task_runs
                .get(&task_id)
                .is_some_and(|runs| !runs.is_empty())
        );

        // 4. Pause & Delete
        handle
            .try_send(UiCommand::SetScheduledTaskEnabled {
                task_id: task_id.clone(),
                enabled: false,
            })
            .expect("pause task");
        let paused = recv_until(&handle, "ScheduledTasksUpdated(paused)", |ev| match ev {
            CoreEvent::ScheduledTasksUpdated { tasks }
                if tasks.iter().any(|t| t.id == task_id && !t.enabled) =>
            {
                Some(tasks)
            }
            _ => None,
        });
        assert!(paused[0].next_run_at_ms.is_none());

        handle
            .try_send(UiCommand::DeleteScheduledTask {
                task_id: task_id.clone(),
            })
            .expect("delete task");
        let remaining = recv_until(&handle, "ScheduledTasksUpdated(deleted)", |ev| match ev {
            CoreEvent::ScheduledTasksUpdated { tasks } if tasks.is_empty() => Some(tasks),
            _ => None,
        });
        assert!(remaining.is_empty());

        handle.shutdown();
    }

    #[test]
    fn wo_223_fallback_execution_switches_on_rate_limit_and_respects_trigger_filters() {
        let agy_calls = Arc::new(AtomicUsize::new(0));
        let pi_calls = Arc::new(AtomicUsize::new(0));
        let codex_calls = Arc::new(AtomicUsize::new(0));

        // Primary Agy returns HTTP 429 rate limit; Fallback 1 Pi returns unavailable; Fallback 2 Codex succeeds!
        let agy_calls_f = Arc::clone(&agy_calls);
        let agy_factory: AgyClientFactory = Arc::new(move |_| {
            agy_calls_f.fetch_add(1, Ordering::SeqCst);
            Err(HarnessError::new("HTTP 429 Too Many Requests: rate limit exceeded"))
        });

        let pi_calls_f = Arc::clone(&pi_calls);
        let pi_factory: PiClientFactory = Arc::new(move |_| {
            pi_calls_f.fetch_add(1, Ordering::SeqCst);
            Err(HarnessError::new("503 service unavailable: backend overloaded"))
        });

        let codex_factory = make_succeeding_codex_factory(
            "回退模型已完成每日健康巡检",
            Arc::clone(&codex_calls),
        );

        let cfg = CoreRuntimeConfig {
            enable_control_pipe: false,
            ..CoreRuntimeConfig::default()
        };
        let handle = CoreRuntime::spawn_in_memory_with_all_factories(
            cfg,
            Some(codex_factory),
            Some(pi_factory),
            Some(agy_factory),
        );

        handle
            .try_send(UiCommand::OpenUncategorizedWorkspace)
            .expect("open ws");
        let ws_id = recv_until(&handle, "WorkspaceOpened", |ev| match ev {
            CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
            _ => None,
        });

        // Case A: Primary Agy (429) -> Fallback 1 Pi (503 unavailable) -> Fallback 2 Codex (succeeds)
        handle
            .try_send(UiCommand::UpsertScheduledTaskWithOptions {
                draft: ScheduledTaskDraft {
                    id: Some("sched-fb-success".into()),
                    workspace_id: ws_id.clone(),
                    name: "回退成功演练".into(),
                    prompt: "请汇总今日构建状态".into(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-4-neon".into()),
                    thinking_level: Some(ThinkingLevel::High),
                    permission_mode: Some("plan".into()),
                    fallback_models: vec![
                        ScheduledTaskFallbackTarget {
                            harness: HarnessKind::Pi,
                            model_id: Some("office/cpa/gpt-6.3-astra".into()),
                            thinking_level: Some(ThinkingLevel::Max),
                        },
                        ScheduledTaskFallbackTarget {
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.3-codex".into()),
                            thinking_level: Some(ThinkingLevel::Medium),
                        },
                    ],
                    fallback_triggers: vec![
                        ScheduledTaskFallbackTrigger::RateLimit,
                        ScheduledTaskFallbackTrigger::Unavailable,
                    ],
                    spec: ScheduleSpec::Daily { hour: 9, minute: 0 },
                    enabled: true,
                },
                run_immediately: true,
            })
            .expect("upsert with run_immediately");

        let (upserted_task, triggered_run, trigger_err) =
            recv_until(&handle, "ScheduledTaskUpserted", |ev| match ev {
                CoreEvent::ScheduledTaskUpserted {
                    task,
                    triggered_run,
                    trigger_error,
                } if task.id == "sched-fb-success" => Some((task, triggered_run, trigger_error)),
                _ => None,
            });
        assert_eq!(upserted_task.fallback_models.len(), 2);
        assert!(triggered_run.is_some());
        assert!(trigger_err.is_none());

        let settled_ok = recv_until(&handle, "ScheduledTaskRunsUpdated(succeeded)", |ev| match ev {
            CoreEvent::ScheduledTaskRunsUpdated { task_id, runs }
                if task_id == "sched-fb-success" =>
            {
                runs.into_iter()
                    .find(|r| r.status == ScheduledRunStatus::Succeeded)
            }
            _ => None,
        });
        assert_eq!(agy_calls.load(Ordering::SeqCst), 1);
        assert_eq!(pi_calls.load(Ordering::SeqCst), 1);
        assert_eq!(codex_calls.load(Ordering::SeqCst), 1);
        let summary = settled_ok
            .result_summary
            .as_deref()
            .expect("result summary contains fallback trail");
        assert!(
            summary.contains("fallback: agy/gemini-4-neon -> pi/office/cpa/gpt-6.3-astra"),
            "missing first fallback hop in summary: {summary}"
        );
        assert!(
            summary.contains("fallback: pi/office/cpa/gpt-6.3-astra -> codex/gpt-5.3-codex"),
            "missing second fallback hop in summary: {summary}"
        );
        assert!(summary.contains("回退模型已完成每日健康巡检"));

        // Case B: Error does NOT match configured fallback_triggers -> MUST fail without calling backup!
        let codex_before = codex_calls.load(Ordering::SeqCst);
        handle
            .try_send(UiCommand::UpsertScheduledTask {
                draft: ScheduledTaskDraft {
                    id: Some("sched-no-trigger-match".into()),
                    workspace_id: ws_id.clone(),
                    name: "不命中回退条件".into(),
                    prompt: "请检查状态".into(),
                    harness: HarnessKind::Pi, // fails with 503 Unavailable
                    model_id: Some("office/cpa/gpt-6.3-astra".into()),
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: vec![ScheduledTaskFallbackTarget {
                        harness: HarnessKind::Codex,
                        model_id: Some("gpt-5.3-codex".into()),
                        thinking_level: None,
                    }],
                    // Only RateLimit enabled; Unavailable is NOT enabled -> must not fall back!
                    fallback_triggers: vec![ScheduledTaskFallbackTrigger::RateLimit],
                    spec: ScheduleSpec::Daily { hour: 10, minute: 0 },
                    enabled: true,
                },
            })
            .expect("upsert non-matching trigger task");
        let _ = recv_until(&handle, "ScheduledTaskUpserted(Case B)", |ev| match ev {
            CoreEvent::ScheduledTaskUpserted { task, .. }
                if task.id == "sched-no-trigger-match" =>
            {
                Some(task)
            }
            _ => None,
        });
        handle
            .try_send(UiCommand::RunScheduledTaskNow {
                task_id: "sched-no-trigger-match".into(),
            })
            .expect("run case B");
        let failed_run = recv_until(&handle, "ScheduledTaskRunsUpdated(failed B)", |ev| match ev {
            CoreEvent::ScheduledTaskRunsUpdated { task_id, runs }
                if task_id == "sched-no-trigger-match" =>
            {
                runs.into_iter()
                    .find(|r| r.status == ScheduledRunStatus::Failed)
            }
            _ => None,
        });
        assert_eq!(
            codex_calls.load(Ordering::SeqCst),
            codex_before,
            "backup model must NOT be invoked when error does not match fallback_triggers"
        );
        assert!(
            failed_run
                .error_summary
                .as_deref()
                .is_some_and(|e| e.contains("503"))
        );

        // Case C: Primary fails with matching trigger, but NO fallback models configured -> fails cleanly
        handle
            .try_send(UiCommand::UpsertScheduledTask {
                draft: ScheduledTaskDraft {
                    id: Some("sched-no-backups".into()),
                    workspace_id: ws_id,
                    name: "无备选失败".into(),
                    prompt: "请检查状态".into(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-4-neon".into()),
                    thinking_level: None,
                    permission_mode: None,
                    fallback_models: Vec::new(),
                    fallback_triggers: Vec::new(),
                    spec: ScheduleSpec::Daily { hour: 11, minute: 0 },
                    enabled: true,
                },
            })
            .expect("upsert case C");
        let _ = recv_until(&handle, "ScheduledTaskUpserted(Case C)", |ev| match ev {
            CoreEvent::ScheduledTaskUpserted { task, .. } if task.id == "sched-no-backups" => {
                Some(task)
            }
            _ => None,
        });
        handle
            .try_send(UiCommand::RunScheduledTaskNow {
                task_id: "sched-no-backups".into(),
            })
            .expect("run case C");
        let failed_c = recv_until(&handle, "ScheduledTaskRunsUpdated(failed C)", |ev| match ev {
            CoreEvent::ScheduledTaskRunsUpdated { task_id, runs }
                if task_id == "sched-no-backups" =>
            {
                runs.into_iter()
                    .find(|r| r.status == ScheduledRunStatus::Failed)
            }
            _ => None,
        });
        assert!(
            failed_c
                .error_summary
                .as_deref()
                .is_some_and(|e| e.contains("429"))
        );

        handle.shutdown();
    }

    #[test]
    fn wo_223_verified_local_session_can_manage_schedules_via_control_plane() {
        let cfg = CoreRuntimeConfig {
            enable_control_pipe: false,
            ..CoreRuntimeConfig::default()
        };
        let handle = CoreRuntime::spawn_in_memory(cfg);

        handle
            .try_send(UiCommand::OpenUncategorizedWorkspace)
            .expect("open ws");
        let ws_id = recv_until(&handle, "WorkspaceOpened", |ev| match ev {
            CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
            _ => None,
        });

        // Create a real local thread to represent an authenticated interactive Pi session.
        handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id.clone(),
                title: "普通用户会话".into(),
                harness: HarnessKind::Pi,
                model_id: None,
                thinking_level: None,
                native_session_id: None,
            })
            .expect("create thread");
        let caller_tid = recv_until(&handle, "ThreadCreated", |ev| match ev {
            CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
            _ => None,
        });
        let caller_principal = format!("pi:{caller_tid}");

        let call_session = |cmd: SessionControlCommand, args: serde_json::Value| {
            match handle
                .control()
                .call(
                    ControlRequest::ExecuteSessionTool {
                        caller_thread_id: caller_tid.clone(),
                        harness: HarnessKind::Pi,
                        caller_principal: caller_principal.clone(),
                        command: cmd,
                        arguments: args,
                    },
                    Duration::from_secs(3),
                )
                .expect("control call")
            {
                ControlResponse::SessionToolResult(reply) => reply,
                other => panic!("unexpected response: {other:?}"),
            }
        };

        // 1. Verified local session MUST still be rejected on system-only ScheduleTrigger!
        let trig_denied = call_session(
            SessionControlCommand::ScheduleTrigger,
            serde_json::json!({ "task_id": "any" }),
        );
        assert!(!trig_denied.ok);
        assert_eq!(trig_denied.status_code, 403);

        // 2. Create -> List -> Status -> Update -> Disable -> Enable -> Run -> Delete
        let created = call_session(
            SessionControlCommand::ScheduleCreate,
            serde_json::json!({
                "workspace": ws_id,
                "prompt": "汇总今日提交记录并输出变更清单",
                "harness": "agy",
                "model_id": "gemini-4-neon",
                "thinking_level": "high",
                "fallback_models": ["pi:office/cpa/gpt-6.3-astra:max"],
                "fallback_triggers": ["rate_limit", "unavailable"],
                "spec": { "kind": "daily", "hour": 9, "minute": 30 },
                "enabled": true
            }),
        );
        assert!(created.ok, "create failed: {:?}", created.body);
        let task_id = created.body["task"]["id"]
            .as_str()
            .expect("task id")
            .to_string();
        assert_eq!(
            created.body["task"]["fallback_models"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        let updated = call_session(
            SessionControlCommand::ScheduleUpdate,
            serde_json::json!({
                "task_id": task_id,
                "name": "每日提交汇总",
                "clear_fallbacks": true
            }),
        );
        assert!(updated.ok, "update failed: {:?}", updated.body);
        assert_eq!(updated.body["task"]["name"], "每日提交汇总");
        assert_eq!(
            updated.body["task"]["fallback_models"]
                .as_array()
                .map(Vec::len),
            Some(0)
        );

        let disabled = call_session(
            SessionControlCommand::ScheduleDisable,
            serde_json::json!({ "task_id": task_id }),
        );
        assert!(disabled.ok);
        assert_eq!(disabled.body["task"]["enabled"], false);

        let enabled = call_session(
            SessionControlCommand::ScheduleEnable,
            serde_json::json!({ "task_id": task_id }),
        );
        assert!(enabled.ok);
        assert_eq!(enabled.body["task"]["enabled"], true);

        let run_resp = call_session(
            SessionControlCommand::ScheduleRun,
            serde_json::json!({ "task_id": task_id }),
        );
        assert!(run_resp.ok, "run failed: {:?}", run_resp.body);
        assert_eq!(run_resp.body["run"]["trigger_source"], "cli_manual");

        let deleted = call_session(
            SessionControlCommand::ScheduleDelete,
            serde_json::json!({ "task_id": task_id }),
        );
        assert!(deleted.ok);
        assert_eq!(deleted.body["deleted"]["id"], task_id);

        handle.shutdown();
    }

    #[test]
    fn wo_223_fallback_trigger_classifier_and_cancel_never_fall_back() {
        // Eligible triggers
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("HTTP 429 Too Many Requests")
            ),
            Some(ScheduledTaskFallbackTrigger::RateLimit)
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("usage limit exceeded / quota_exhausted")
            ),
            Some(ScheduledTaskFallbackTrigger::QuotaExhausted)
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::TimedOut,
                Some("worker stopped")
            ),
            Some(ScheduledTaskFallbackTrigger::StartupTimeout)
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("initialize timeout after 10s")
            ),
            Some(ScheduledTaskFallbackTrigger::StartupTimeout)
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("failed to spawn agy: binary missing (os error 2)")
            ),
            Some(ScheduledTaskFallbackTrigger::Unavailable)
        );

        // Non-eligible errors MUST NEVER trigger fallback
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Cancelled,
                Some("HTTP 429 Too Many Requests")
            ),
            None
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Succeeded,
                Some("rate limit")
            ),
            None
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("401 Unauthorized: invalid_api_key")
            ),
            None
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("content_policy violation")
            ),
            None
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("context_length_exceeded")
            ),
            None
        );
        assert_eq!(
            classify_scheduled_fallback_trigger(
                WatchTerminalOutcome::Failed,
                Some("ordinary script assertion failed")
            ),
            None
        );
    }
}
