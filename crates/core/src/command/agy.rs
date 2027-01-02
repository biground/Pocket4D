//! agy client lifecycle, catalog/config overrides, prompt dispatch, disconnect handling, event stream processing, and background/wake observation.

use std::path::Path;

use super::*;
use crate::harness::agy::{
    AgyModeEntry, compact_tool_name, extract_agy_plan_from_tool_call, is_agy_plan_tool_call,
};
use crate::model::{
    AgyBackgroundSubagentItem, AgyBackgroundTaskItem, AgyModeOption, AgyPlanSnapshot,
    InteractionResolution, WorktreePolicy,
};

const MAX_AGY_NATIVE_SCHEDULE_EXEMPT_SECS: f64 = 86_400.0;

fn unwrap_agy_schedule_args(
    value: Option<&serde_json::Value>,
    depth: u8,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    if depth > 6 {
        return None;
    }
    let val = value?;
    if let Some(s) = val.as_str() {
        let parsed = serde_json::from_str::<serde_json::Value>(s).ok()?;
        return unwrap_agy_schedule_args(Some(&parsed), depth + 1);
    }
    let obj = val.as_object()?;
    for wrapper in ["input", "arguments", "params", "parameters"] {
        if let Some(inner) = obj.get(wrapper)
            && let Some(unwrapped) = unwrap_agy_schedule_args(Some(inner), depth + 1)
        {
            return Some(unwrapped);
        }
    }
    Some(obj.clone())
}

/// Detects an `agy` native blocking `schedule` / `Run schedule` tool call carrying an explicit
/// positive `DurationSeconds` (and no `CronExpression`) for WO-192 belt-and-suspenders watchdog
/// false-alarm exemption.
pub(crate) fn extract_agy_native_schedule_duration(
    update: &AgyToolCallUpdate,
) -> Option<Duration> {
    let is_native_schedule_tool = if let Some(name) =
        update.name.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        matches!(compact_tool_name(name).as_str(), "schedule" | "runschedule")
    } else if let Some(title) =
        update.title.as_deref().map(str::trim).filter(|s| !s.is_empty())
    {
        let compact = compact_tool_name(title);
        let lower = title.to_ascii_lowercase();
        matches!(compact.as_str(), "schedule" | "runschedule")
            || lower == "run schedule"
            || lower.starts_with("run schedule ")
            || lower.starts_with("run schedule:")
    } else {
        false
    };
    if !is_native_schedule_tool {
        return None;
    }
    let args = unwrap_agy_schedule_args(update.args.as_ref(), 0)?;
    for cron_key in ["CronExpression", "cronExpression", "cron_expression"] {
        if matches!(
            args.get(cron_key),
            Some(serde_json::Value::String(s)) if !s.trim().is_empty()
        ) {
            return None;
        }
    }
    let raw_duration = ["DurationSeconds", "durationSeconds", "duration_seconds"]
        .into_iter()
        .find_map(|key| args.get(key).filter(|v| !v.is_null()))?;
    let secs = match raw_duration {
        serde_json::Value::Number(n) => n.as_f64()?,
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(secs.min(MAX_AGY_NATIVE_SCHEDULE_EXEMPT_SECS)).ok()
}

pub(super) struct AgyUnfinishedFrame {
    request_id: i64,
    message_id: Option<String>,
    filter: PredictionFilter,
    // ACP text updates lack a request ID. If an anonymous message acquires
    // an ID mid-frame, keep each possible continuation separate until resolved.
    replies: Vec<AgyPossibleReply>,
}

struct AgyPossibleReply {
    id: String,
    text: String,
    filter: PredictionFilter,
}

fn recovered_diff_block(file: UnifiedDiffFile) -> serde_json::Value {
    use crate::model::DiffLineKind;
    let mut diff = String::new();
    for hunk in file.hunks {
        diff.push_str(&hunk.header);
        diff.push('\n');
        for line in hunk.lines {
            diff.push(match line.kind {
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
                DiffLineKind::Context => ' ',
            });
            diff.push_str(&line.content);
            diff.push('\n');
        }
    }
    serde_json::json!({ "type": "diff", "path": file.path, "diff": diff })
}

impl ActiveAgyToolState {
    // Tool cards are a lossy projection (e.g. ACP diff inputs and background
    // markers). Keep the exact merge inputs off heap until the last possible
    // follow-up. Completed cards and plans share a file owned by the turn.
    // Large running cards share a separate file that can outlive the turn.
    fn offload(
        &mut self,
        turn: Option<&mut ActiveAgyTurn>,
        running: Option<&HashMap<String, Self>>,
    ) -> std::io::Result<()> {
        use std::io::{BufWriter, Seek, SeekFrom, Write};
        let update = &mut self.update;
        if update.args.is_none() && update.raw_output.is_none() && update.content.is_empty() {
            return Ok(());
        }
        let payload = (&update.args, &update.raw_output, &update.content);
        let (file, start, end) = if let Some(turn) = turn {
            if turn.completed_tool_file.is_none() {
                turn.completed_tool_file = Some(Arc::new(tempfile::tempfile()?));
            }
            let file = turn.completed_tool_file.as_ref().unwrap();
            let mut writer = BufWriter::new(file.as_ref());
            let start = writer.seek(SeekFrom::End(0))?;
            serde_json::to_writer(&mut writer, &payload)?;
            writer.flush()?;
            (Arc::clone(file), start, writer.stream_position()?)
        } else {
            // Running cards may outlive many turns under Unknown. Their file
            // belongs to the outstanding snapshots, not to any particular turn.
            // The last outstanding tool releases it with no separate registry.
            let mut spool = tempfile::spooled_tempfile(crate::model::STREAM_TOOL_PREVIEW_BYTES);
            serde_json::to_writer(&mut spool, &payload)?;
            if !spool.is_rolled() {
                return Ok(());
            }
            let len = spool.stream_position()?;
            if let Some(tools) = running
                && let Some((file, _, _)) =
                    tools.values().find_map(|tool| tool.saved_payload.as_ref())
            {
                // Reuse gaps left by replaced or completed tools. Only sibling
                // ranges are live, as this wire ID was removed before merging.
                let mut occupied: Vec<_> = tools
                    .values()
                    .filter_map(|tool| tool.saved_payload.as_ref())
                    .map(|(_, offset, size)| (*offset, *size))
                    .collect();
                occupied.sort_unstable();
                let mut start = 0;
                for (offset, size) in occupied {
                    if offset - start >= len {
                        break;
                    }
                    start = offset + size;
                }
                let mut dest = file.as_ref();
                dest.seek(SeekFrom::Start(start))?;
                spool.rewind()?;
                if std::io::copy(&mut spool, &mut dest)? != len {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                (Arc::clone(file), start, start + len)
            } else {
                (Arc::new(spool.into_file()?), 0, len)
            }
        };
        self.saved_payload = Some((file, start, end - start));
        self.saved_raw_output = update.raw_output.as_ref().is_some_and(|raw| !raw.is_null());
        update.args = None;
        update.raw_output = None;
        update.content = Vec::new();
        Ok(())
    }

    // A damaged scratch file must never swallow a terminal update. Reuse the
    // SQLite projection when available and always process the incoming frame.
    fn restore_for_merge(
        &mut self,
        db: &mut WorkbenchDb,
        tid: &str,
        now: i64,
        patch: Option<&AgyToolCallUpdate>,
    ) {
        let Err(err) = self.restore_payload() else {
            return;
        };
        let _ = db.append_journal_event(
            Some(tid),
            "agy.tool.snapshot_read_failed",
            &serde_json::json!({
                "tool_call_id": self.update.tool_call_id,
                "item_id": self.item_id,
                "error": err.to_string(),
            })
            .to_string(),
            now,
        );
        if self.item_id.is_empty() {
            // Plan tools have no transcript card. Keep the last displayed plan
            // until the next frame supplies entries.
            return;
        }
        let Ok(Some(card)) = db.recover_tool_card(tid, &self.item_id) else {
            return;
        };
        let output = match card.payload {
            ToolPayload::Command {
                command,
                cwd,
                output,
                ..
            } => {
                self.update.args = Some(serde_json::json!({
                    "CommandLine": command, "Cwd": cwd, "toolSummary": card.summary
                }));
                output
            }
            ToolPayload::ReadResult { path, preview, .. } => {
                self.update.args = Some(serde_json::json!({ "TargetFile": path }));
                preview
            }
            ToolPayload::Text { detail } => detail,
            ToolPayload::Diff { files } => {
                // Restore ACP content so subsequent updates and confirmation
                // still use the normal tool projection and merge rules.
                if patch.is_none_or(|p| p.content.is_empty()) {
                    self.update.content = files.into_iter().map(recovered_diff_block).collect();
                }
                return;
            }
        };
        // SQLite stores the projected text. Restore its source field so
        // merge_from can replace content and rawOutput independently.
        if self.saved_raw_output {
            self.update.raw_output = Some(serde_json::Value::String(output));
        } else if !output.is_empty() && patch.is_none_or(|p| p.content.is_empty()) {
            self.update
                .content
                .push(serde_json::json!({"type":"text", "text":output}));
        }
    }

    fn restore_payload(&mut self) -> std::io::Result<()> {
        use std::io::{BufReader, Read, Seek, SeekFrom};
        if let Some((file, start, len)) = self.saved_payload.take() {
            let mut reader = file.as_ref();
            reader.seek(SeekFrom::Start(start))?;
            (
                self.update.args,
                self.update.raw_output,
                self.update.content,
            ) = serde_json::from_reader(BufReader::new(reader.take(len)))?;
        }
        Ok(())
    }
}

impl ActiveAgyTurn {
    // ACP may omit the message ID on either the old tail or the new reply.
    // Defer on any open frame and preserve FIFO order until its owner's RPC
    // settles, even if CLOSE arrives first.
    fn deferred_steer_queue(&mut self) -> Option<&mut Vec<QueuedAgyPrompt>> {
        if self.deferred_steers.is_none() {
            let owner = self.unfinished_frames.last()?;
            self.deferred_steers = Some((owner.request_id, Vec::new()));
        }
        self.deferred_steers.as_mut().map(|(_, prompts)| prompts)
    }

    fn route_agy_text(
        &mut self,
        message_id: Option<String>,
        text: String,
    ) -> Vec<(Option<String>, String)> {
        let concurrent = self.in_flight_prompt_ids.len() > 1;
        let frames = &mut self.unfinished_frames;
        let index = frames
            .iter()
            .rposition(|f| f.message_id == message_id)
            .or_else(|| match message_id.as_ref() {
                None => frames.len().checked_sub(1),
                Some(_) if self.active_text_message_id == message_id => None,
                Some(_) => frames.iter().rposition(|f| f.message_id.is_none()),
            });
        let Some(index) = index else {
            return vec![(message_id, text)];
        };
        let frame = &mut frames[index];
        let visible = if frame.message_id.is_none()
            && (concurrent || !frame.replies.is_empty())
            && let Some(id) = &message_id
        {
            // Never advance the anonymous filter on a new ID alone. An old
            // suffix may itself acquire an ID, even one character at a time.
            let pos = match frame.replies.iter().position(|r| r.id == *id) {
                Some(pos) => pos,
                None => {
                    frame.replies.push(AgyPossibleReply {
                        id: id.clone(),
                        text: String::new(),
                        filter: frame.filter.clone(),
                    });
                    frame.replies.len() - 1
                }
            };
            let reply = &mut frame.replies[pos];
            reply.text.push_str(&text);
            let Some(visible) = reply.filter.push_continuation(&text) else {
                return vec![(message_id, frame.replies.remove(pos).text)];
            };
            if reply.filter.has_unfinished_frame() {
                return Vec::new();
            }
            frame.replies.remove(pos);
            visible
        } else {
            let Some(visible) = frame.filter.push_continuation(&text) else {
                return vec![(message_id, text)];
            };
            if frame.filter.has_unfinished_frame() {
                return Vec::new();
            }
            debug_assert!(!frame.filter.has_partial_close());
            visible
        };
        let mut ready: Vec<_> = frames
            .remove(index)
            .replies
            .into_iter()
            .map(|reply| (Some(reply.id), reply.text))
            .collect();
        if !visible.is_empty() {
            ready.push((message_id, visible));
        }
        ready
    }
}

impl CoreWorker {
    pub(super) fn effective_worktree_forbid_dirs(
        &self,
        local_tid: &str,
        workspace_id: &str,
    ) -> Vec<String> {
        let mut dirs = Vec::new();
        let cwd = self
            .db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(workspace_id).ok().flatten())
            .filter(|s| !s.trim().is_empty());
        if let Some(ref path) = cwd
            && let Ok(related) = self.db.collect_related_forbid_worktree_dirs(path)
        {
            for d in related {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        if self.db.get_project_worktree_policy(workspace_id).ok().flatten()
            == Some(WorktreePolicy::Forbid)
            && let Some(proj_path) = self.db.get_project_path(workspace_id).ok().flatten()
        {
            let norm = crate::model::normalize_local_workspace_path(&proj_path);
            if !norm.is_empty() && !dirs.contains(&norm) {
                dirs.push(norm);
            }
        }
        dirs.sort();
        dirs
    }

    pub(super) fn trigger_agy_quota_refresh(&mut self, force: bool) {
        const QUOTA_COOLDOWN_MS: u64 = 300_000;
        const QUOTA_MAX_BACKOFF_MS: u64 = 3_600_000;

        if self.agy_quota_in_flight {
            return;
        }
        let target: Option<(Option<PathBuf>, Vec<(String, String)>)> = match &self.agy_quota_mode {
            CoreAgyMode::Disabled => None,
            CoreAgyMode::AutoDiscover { override_path } => Some((override_path.clone(), Vec::new())),
            CoreAgyMode::CustomLaunch(cfg) => Some((Some(cfg.program.clone()), cfg.env.clone())),
        };
        let Some((override_or_program, extra_env)) = target else {
            if force {
                self.emit(CoreEvent::AgyQuotaUpdated {
                    quota: self.agy_quota.clone(),
                    refreshing: false,
                    error: Some("agy 适配器未启用".to_string()),
                });
            }
            return;
        };

        if !force
            && let Some(last) = self.agy_quota_last_fetched_at
        {
            let shift = self.agy_quota_failure_count.min(4);
            let cooldown_ms = QUOTA_COOLDOWN_MS
                .saturating_mul(1u64 << shift)
                .min(QUOTA_MAX_BACKOFF_MS);
            if last.elapsed() < Duration::from_millis(cooldown_ms) {
                return;
            }
        }

        let is_custom = matches!(self.agy_quota_mode, CoreAgyMode::CustomLaunch(_));
        let cwd = self
            .db
            .list_projects(unix_epoch_ms())
            .ok()
            .and_then(|projects| {
                projects
                    .into_iter()
                    .map(|p| PathBuf::from(p.path))
                    .find(|p| p.is_dir())
            })
            .or_else(|| std::env::current_dir().ok());

        self.agy_quota_in_flight = true;
        self.emit(CoreEvent::AgyQuotaUpdated {
            quota: self.agy_quota.clone(),
            refreshing: true,
            error: None,
        });

        let tx = self.async_result_tx.clone();
        let shared_cancel = Arc::clone(&self.shared);
        let (done_tx, done_rx) = flume::bounded::<()>(1);
        let spawn_res = thread::Builder::new()
            .name("agy-quota-fetch".to_string())
            .spawn(move || {
                struct QuotaInFlightGuard {
                    tx: Sender<WorkerAsyncResult>,
                    done_tx: Sender<()>,
                    force: bool,
                    sent: bool,
                }
                impl Drop for QuotaInFlightGuard {
                    fn drop(&mut self) {
                        if !self.sent {
                            let _ = self.tx.send(WorkerAsyncResult::AgyQuotaFetched {
                                result: Err(AgyQuotaFetchError::from_kind(
                                    AgyQuotaErrorKind::ProcessFailed,
                                    None,
                                )),
                                force: self.force,
                            });
                        }
                        let _ = self.done_tx.try_send(());
                    }
                }
                let mut guard = QuotaInFlightGuard {
                    tx: tx.clone(),
                    done_tx,
                    force,
                    sent: false,
                };
                let program = if is_custom {
                    override_or_program
                } else {
                    crate::process::discover_agy_binary(override_or_program.as_deref())
                };
                let result = match program {
                    Some(bin) => fetch_agy_quota_cancellable(
                        &bin,
                        cwd.as_deref(),
                        &extra_env,
                        DEFAULT_AGY_QUOTA_TIMEOUT,
                        &shared_cancel.shutdown_requested,
                    ),
                    None => Err(AgyQuotaFetchError::from_kind(
                        AgyQuotaErrorKind::BinaryNotFound,
                        None,
                    )),
                };
                guard.sent = true;
                let _ = tx.send(WorkerAsyncResult::AgyQuotaFetched { result, force });
            });
        match spawn_res {
            Ok(handle) => {
                self.agy_quota_worker = Some(handle);
                self.agy_quota_done_rx = Some(done_rx);
            }
            Err(_) => {
                self.agy_quota_in_flight = false;
                self.emit(CoreEvent::AgyQuotaUpdated {
                    quota: self.agy_quota.clone(),
                    refreshing: false,
                    error: Some("无法启动 agy 额度查询后台线程".to_string()),
                });
            }
        }
    }

    pub(super) fn schedule_agy_usage_collect(
        &mut self,
        local_tid: &str,
        observation: AgyTurnObservation,
        now: i64,
    ) {
        let native_sid = self
            .agy_session_ids
            .get(local_tid)
            .cloned()
            .or_else(|| {
                self.db
                    .get_thread_metadata(local_tid, now)
                    .ok()
                    .flatten()
                    .and_then(|m| m.native_session_id)
            });
        let entry = self
            .agy_usage_generations
            .entry(local_tid.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
        let generation = *entry;
        if self.agy_usage_in_flight.contains(local_tid) {
            if let Some(existing) = self.agy_usage_queued.get_mut(local_tid) {
                existing.generation = generation;
                if native_sid.is_some() {
                    existing.native_sid = native_sid;
                }
                existing.observation.merge_newer(observation);
            } else {
                self.agy_usage_queued.insert(
                    local_tid.to_string(),
                    PendingAgyUsageCollect {
                        generation,
                        native_sid,
                        observation,
                    },
                );
            }
            return;
        }
        let job = PendingAgyUsageCollect {
            generation,
            native_sid,
            observation,
        };
        self.dispatch_agy_usage_collect_job(local_tid.to_string(), job);
    }

    pub(super) fn dispatch_agy_usage_collect_job(
        &mut self,
        thread_id: String,
        job: PendingAgyUsageCollect,
    ) {
        self.agy_usage_in_flight.insert(thread_id.clone());
        let tx = self.async_result_tx.clone();
        let agy_native_home = self.agy_native_home.clone();
        let pricing = Arc::clone(&self.price_catalog);
        let tid_bg = thread_id.clone();
        let generation = job.generation;
        let spawn_res = thread::Builder::new()
            .name("agy-usage-collect".to_string())
            .spawn(move || {
                struct UsageInFlightGuard {
                    tx: Sender<WorkerAsyncResult>,
                    thread_id: String,
                    generation: u64,
                    sent: bool,
                }
                impl Drop for UsageInFlightGuard {
                    fn drop(&mut self) {
                        if !self.sent {
                            let _ = self.tx.send(WorkerAsyncResult::AgyUsageCollected {
                                thread_id: self.thread_id.clone(),
                                generation: self.generation,
                                usage: crate::model::SessionUsageSnapshot::empty(),
                            });
                        }
                    }
                }
                let mut guard = UsageInFlightGuard {
                    tx: tx.clone(),
                    thread_id: tid_bg.clone(),
                    generation,
                    sent: false,
                };
                let usage = collect_agy_session_usage(
                    job.native_sid.as_deref(),
                    agy_native_home.as_deref(),
                    &job.observation,
                    &pricing,
                );
                guard.sent = true;
                let _ = tx.send(WorkerAsyncResult::AgyUsageCollected {
                    thread_id: tid_bg,
                    generation,
                    usage,
                });
            });
        if spawn_res.is_err() {
            self.agy_usage_in_flight.remove(&thread_id);
            self.agy_usage_generations.remove(&thread_id);
        }
    }

    pub(super) fn touch_agy_activity(&mut self, local_tid: &str) {
        if self.agy_clients.contains_key(local_tid) {
            self.agy_last_activity_at
                .entry(local_tid.to_string())
                .or_insert_with(|| reclaim::SessionIdleTimer::new(Instant::now(), false))
                .touch();
        }
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
    }

    pub(super) fn compute_agy_background_status(
        &self,
        local_tid: &str,
        native_status_override: Option<AgyNativeStatus>,
    ) -> AgyBackgroundStatus {
        let tracker = self.agy_background_trackers.get(local_tid);
        let detached_task_count = tracker.map_or(0, AgyBackgroundTracker::active_task_count);
        let running_subagent_count =
            tracker.map_or(0, AgyBackgroundTracker::running_subagent_count);
        let tasks: Vec<AgyBackgroundTaskItem> = tracker
            .map(|t| {
                t.active_tasks()
                    .values()
                    .map(|task| {
                        let summary = if !task.summary.trim().is_empty() {
                            task.summary.clone()
                        } else if let Some(ref cmd) = task.command
                            && !cmd.trim().is_empty()
                        {
                            crate::model::sanitize_single_line_summary(cmd)
                        } else {
                            task.tool_name.clone()
                        };
                        AgyBackgroundTaskItem {
                            task_id: task.task_id.clone(),
                            tool_item_id: task.tool_item_id.clone(),
                            tool_name: task.tool_name.clone(),
                            summary,
                            status: "运行中".to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let subagents: Vec<AgyBackgroundSubagentItem> = tracker
            .map(|t| {
                t.running_subagents()
                    .values()
                    .map(|sub| AgyBackgroundSubagentItem {
                        subagent_id: sub.subagent_id.clone(),
                        tool_item_id: sub.tool_item_id.clone(),
                        description: if !sub.description.trim().is_empty() {
                            sub.description.clone()
                        } else {
                            sub.subagent_id.clone()
                        },
                        role: sub.role.clone(),
                        status: "运行中".to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let wake_observing = self
            .agy_wake_observers
            .get(local_tid)
            .is_some_and(AgyWakeObserver::is_observing);
        let native_status = native_status_override.unwrap_or_else(|| {
            self.agy_wake_observers
                .get(local_tid)
                .map_or(AgyNativeStatus::Unknown, AgyWakeObserver::last_native_status)
        });
        let (gate_state, _) = evaluate_agy_background_gate(
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status,
        );
        let keepalive_active = !gate_state.is_explicitly_zero();
        let summary = format_agy_background_summary(
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status,
        );
        AgyBackgroundStatus {
            detached_task_count,
            running_subagent_count,
            wake_observing,
            native_status: native_status.code().to_string(),
            keepalive_active,
            summary,
            tasks,
            subagents,
        }
    }

    pub(super) fn emit_agy_background_status(
        &mut self,
        local_tid: &str,
        native_status_override: Option<AgyNativeStatus>,
    ) -> AgyBackgroundStatus {
        if let Some(status) = native_status_override
            && let Some(obs) = self.agy_wake_observers.get_mut(local_tid)
        {
            obs.set_last_native_status(status);
        }
        let status = self.compute_agy_background_status(local_tid, native_status_override);
        if self.agy_last_emitted_bg_status.get(local_tid) != Some(&status) {
            self.agy_last_emitted_bg_status
                .insert(local_tid.to_string(), status.clone());
            self.emit(CoreEvent::AgyBackgroundStatusUpdated {
                thread_id: local_tid.to_string(),
                status: status.clone(),
            });
        }
        status
    }

    pub(super) fn acp_factory_for(&self, harness: HarnessKind) -> Option<&AgyClientFactory> {
        match harness {
            HarnessKind::Agy => self.agy_factory.as_ref(),
            h if h.is_acp() => self.acp_factories.get(&h),
            _ => None,
        }
    }

    pub(super) fn acp_harness_for_thread(&self, local_tid: &str, now: i64) -> HarnessKind {
        if let Some(client) = self.agy_clients.get(local_tid) {
            return client.harness();
        }
        self.db
            .get_thread_metadata(local_tid, now)
            .ok()
            .flatten()
            .map(|m| m.harness)
            .filter(|h| h.is_acp())
            .unwrap_or(HarnessKind::Agy)
    }

    pub(super) fn shutdown_all_agy(&mut self) {
        self.shared
            .shutdown_requested
            .store(true, Ordering::Release);
        if let Some(done_rx) = self.agy_quota_done_rx.take()
            && done_rx.recv_timeout(Duration::from_secs(2)).is_ok()
            && let Some(handle) = self.agy_quota_worker.take()
        {
            let _ = handle.join();
        }
        self.agy_quota_worker = None;
        self.agy_quota_in_flight = false;
        for harness in HarnessKind::ALL.into_iter().filter(|h| h.is_acp()) {
            self.session_credentials.revoke_for_harness(harness);
        }
        let rxs = std::mem::take(&mut self.agy_reclaim_done_rxs);
        for (_, rx) in rxs {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        let workers = std::mem::take(&mut self.agy_reclaim_workers);
        for (_, handle) in workers {
            let _ = handle.join();
        }
        let clients = std::mem::take(&mut self.agy_clients);
        for (_, mut client) in clients {
            let _ = client.shutdown(Duration::from_secs(3));
        }
        for queue in self.agy_lifecycles.values_mut() {
            queue.finish_reclaim();
            queue.mark_stopped();
        }
        let active_agy_tids: Vec<String> = self.active_agy_turns.keys().cloned().collect();
        self.agy_lifecycles.clear();
        self.agy_last_activity_at.clear();
        self.agy_auto_reclaim_blocked_kinds.clear();
        self.agy_session_ids.clear();
        self.agy_config_options.clear();
        self.agy_available_models.clear();
        self.agy_prompt_image_support.clear();
        self.agy_current_modes.clear();
        self.agy_pending_mode_restore.clear();
        self.agy_pending_recycle_threads.clear();
        self.active_agy_turns.clear();
        self.pending_remote_acp_steer_replies.clear();
        self.agy_aborted_prompt_ids.clear();
        self.pending_agy_interactions.clear();
        self.agy_background_trackers.clear();
        self.agy_inflight_tools_by_wire_id.clear();
        self.agy_wake_observers.clear();
        self.agy_last_emitted_bg_status.clear();
        for tid in active_agy_tids {
            self.clear_child_turn_activity(&tid);
        }
    }

    pub(super) fn emit_acp_catalog(
        &self,
        harness: HarnessKind,
        config_options: &[AgyConfigOption],
        available_models: &[AgyAvailableModel],
        fallback_current_model: Option<&str>,
    ) -> (Option<String>, Option<ThinkingLevel>) {
        let (models, levels, current_model, current_thinking) =
            project_acp_config_options(harness, config_options, available_models, fallback_current_model);
        if !models.is_empty() {
            self.peer_shared.set_live_catalog_models(
                harness,
                models.iter().map(|m| m.id.clone()).collect(),
            );
            self.emit(CoreEvent::ModelsLoaded { harness, models });
        }
        if !levels.is_empty() {
            self.emit(CoreEvent::ThinkingLevelsLoaded { harness, levels });
        }
        (current_model, current_thinking)
    }

    pub(super) fn try_emit_opencode_cli_models(
        &self,
        op: &str,
        cwd: Option<&Path>,
        fallback_error: &str,
    ) {
        let target: Option<(PathBuf, Vec<(String, String)>)> = match &self.opencode_mode {
            CoreOpenCodeMode::Disabled => None,
            CoreOpenCodeMode::AutoDiscover { override_path } => {
                crate::process::discover_opencode_binary(override_path.as_deref())
                    .map(|bin| (bin, Vec::new()))
            }
            CoreOpenCodeMode::CustomLaunch(cfg) => Some((cfg.program.clone(), cfg.env.clone())),
        };
        if let Some((bin, extra_env)) = target
            && let Ok(models) = list_opencode_models_via_cli(
                &bin,
                cwd,
                &extra_env,
                DEFAULT_OPENCODE_MODELS_CLI_TIMEOUT,
            )
            && !models.is_empty()
        {
            self.peer_shared.set_live_catalog_models(
                HarnessKind::OpenCode,
                models.iter().map(|m| m.id.clone()).collect(),
            );
            self.emit(CoreEvent::ModelsLoaded {
                harness: HarnessKind::OpenCode,
                models,
            });
            return;
        }
        self.emit(CoreEvent::Error {
            operation: op.to_string(),
            message: fallback_error.to_string(),
        });
    }

    pub(super) fn sync_agy_thread_config_from_options(
        &mut self,
        local_tid: &str,
        current_model: Option<String>,
        current_thinking: Option<ThinkingLevel>,
        now: i64,
    ) {
        let Some(meta) = self.db.get_thread_metadata(local_tid, now).ok().flatten() else {
            return;
        };
        let next_model = current_model.or_else(|| meta.model_id.clone());
        let next_thinking = current_thinking.or(meta.thinking_level);
        if (next_model != meta.model_id || next_thinking != meta.thinking_level)
            && self
                .db
                .update_thread_config(local_tid, next_model.as_deref(), next_thinking, now)
                .unwrap_or(false)
        {
            self.emit(CoreEvent::ThreadConfigUpdated {
                thread_id: local_tid.to_string(),
                model_id: next_model,
                thinking_level: next_thinking,
            });
        }
    }

    pub(super) fn live_agy_current_model(&self, local_tid: &str) -> Option<String> {
        self.agy_config_options
            .get(local_tid)
            .and_then(|opts| {
                opts.iter()
                    .find(|o| o.category.as_deref() == Some("model") || o.id == "model")
                    .map(|o| o.current_value.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                self.agy_clients
                    .get(local_tid)
                    .and_then(AgyClient::acp_reported_model)
            })
    }

    pub(super) fn live_agy_session_family(
        &self,
        local_tid: &str,
        fallback_model: Option<&str>,
    ) -> Option<AgyModelFamily> {
        let client = self.agy_clients.get(local_tid)?;
        if let Some(family) = client.opened_model_family() {
            return Some(family);
        }
        let live_model = self.live_agy_current_model(local_tid);
        Some(agy_model_family_for_model(
            live_model.as_deref().or(fallback_model),
        ))
    }

    pub(super) fn validate_agy_model_against_live_catalog(
        &self,
        local_tid: &str,
        desired_model: &str,
    ) -> Result<(), HarnessError> {
        let trimmed_mid = desired_model.trim();
        if trimmed_mid.is_empty() {
            return Ok(());
        }
        let Some(current_opts) = self.agy_config_options.get(local_tid) else {
            return Ok(());
        };
        let available: Vec<&str> = current_opts
            .iter()
            .find(|o| o.category.as_deref() == Some("model") || o.id == "model")
            .map(|o| o.options.iter().map(|c| c.value.as_str()).collect())
            .unwrap_or_default();
        if !available.is_empty()
            && resolve_agy_model_config_target(current_opts, trimmed_mid).is_none()
        {
            return Err(HarnessError::new(format!(
                "agy 当前会话不支持模型 '{trimmed_mid}'（可用列表：[{}]）",
                available.join(", ")
            )));
        }
        Ok(())
    }

    /// Resets the native `agy` session binding and shuts down any live client when switching
    /// across model families (e.g. `Gemini <-> Claude/Other`), ensuring a clean native session
    /// without historical rules leakage (`WO-175`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reset_agy_native_session_for_model_family_switch(
        &mut self,
        local_tid: &str,
        previous_family: AgyModelFamily,
        next_family: AgyModelFamily,
        previous_model: Option<&str>,
        next_model: Option<&str>,
        previous_native_sid: Option<&str>,
        now: i64,
    ) {
        let prev_sid = previous_native_sid
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.agy_session_ids.get(local_tid).cloned());
        self.agy_pending_mode_restore.remove(local_tid);
        self.shutdown_agy_session_for_thread(local_tid);
        let _ = self.db.update_thread_native_session(local_tid, None, now);
        let _ = self
            .db
            .advance_thread_native_epoch_for_relay(local_tid, None, now);
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: None,
        });
        let _ = self.db.append_journal_event(
            Some(local_tid),
            "agy.session.model_family_reset",
            &serde_json::json!({
                "previous_native_session_id": prev_sid,
                "previous_model": previous_model,
                "next_model": next_model,
                "previous_family": previous_family.code(),
                "next_family": next_family.code(),
            })
            .to_string(),
            now,
        );
    }

    /// Finalizes post-commit runtime side effects for a deferred cross-family native session reset
    /// after [`WorkbenchDb::commit_thread_config_atomically`] has already cleared
    /// `native_session_id` and advanced `native_epoch` inside one SQLite `IMMEDIATE` transaction
    /// (`P1-R7-05`).
    pub(super) fn finalize_committed_deferred_agy_model_family_reset(
        &mut self,
        local_tid: &str,
        reset: DeferredAgyModelFamilyReset,
        now: i64,
    ) {
        let prev_sid = reset
            .previous_native_sid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.agy_session_ids.get(local_tid).cloned());
        self.agy_pending_mode_restore.remove(local_tid);
        self.shutdown_agy_session_for_thread(local_tid);
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: None,
        });
        let _ = self.db.append_journal_event(
            Some(local_tid),
            "agy.session.model_family_reset",
            &serde_json::json!({
                "previous_native_session_id": prev_sid,
                "previous_model": reset.previous_model,
                "next_model": reset.next_model,
                "previous_family": reset.previous_family.code(),
                "next_family": reset.next_family.code(),
            })
            .to_string(),
            now,
        );
    }

    pub(super) fn ensure_agy_client_for_thread(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        target_model_id: Option<&str>,
        submitted_at: Option<Instant>,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        self.ensure_agy_client_for_thread_inner(
            local_tid,
            workspace_id,
            target_model_id,
            submitted_at,
            None,
            false,
            None,
            now,
        )
    }

    /// Cold-resumes an ACP client while verifying explicit model and thinking-level expectations
    /// BEFORE any DB/event/mode side effects or `deferred_events` interaction replay (`P1-R15-02`).
    pub(super) fn ensure_agy_client_for_thread_verifying_config(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        expected_model: Option<&str>,
        expected_thinking: Option<ThinkingLevel>,
        submitted_at: Option<Instant>,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        self.ensure_agy_client_for_thread_inner(
            local_tid,
            workspace_id,
            expected_model,
            submitted_at,
            None,
            false,
            Some((expected_model, expected_thinking)),
            now,
        )
    }

    pub(super) fn ensure_agy_client_for_thread_with_launch_hint(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        submitted_at: Option<Instant>,
        force_skip_permissions: bool,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        self.ensure_agy_client_for_thread_inner(
            local_tid,
            workspace_id,
            None,
            submitted_at,
            Some(force_skip_permissions),
            false,
            None,
            now,
        )
    }

    /// Ensures a live ACP client specifically for remote `update_thread_config` mode switching
    /// (`P1-R3-01`, `P1-R4-01`, `P1-R4-02`, `P1-R4-03`): accepts `target_model_override` so
    /// combined cross-family requests launch directly in the final target model family, and
    /// defers ALL irreversible side effects (cross-family native reset/epoch advance, permission
    /// restart journal, `native_session_id` DB binding, catalog/modes events, `agy_pending_mode_restore`
    /// consumption, background observer init, and retained `deferred_events`) into
    /// `AgyEnsureOutcome::deferred_commit` until `session/set_mode` and DB persistence succeed.
    pub(super) fn ensure_agy_client_for_remote_mode_switch(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        target_model_override: Option<&str>,
        submitted_at: Option<Instant>,
        force_skip_permissions: bool,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        self.ensure_agy_client_for_thread_inner(
            local_tid,
            workspace_id,
            target_model_override,
            submitted_at,
            Some(force_skip_permissions),
            true,
            None,
            now,
        )
    }

    pub(super) fn shutdown_agy_client_for_permission_restart(&mut self, local_tid: &str) {
        let harness = self
            .agy_clients
            .get(local_tid)
            .map(AgyClient::harness)
            .unwrap_or(HarnessKind::Agy);
        self.session_credentials
            .revoke_for_thread(local_tid, Some(harness));
        self.agy_session_ids.remove(local_tid);
        self.agy_aborted_prompt_ids.remove(local_tid);
        self.clear_pending_remote_acp_steer_replies(local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_config_options.remove(local_tid);
        self.agy_available_models.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_current_modes.remove(local_tid);
        self.take_agy_pending_recycle_and_record_mode_restore(local_tid);
        self.agy_lifecycles.remove(local_tid);
        if let Some(mut client) = self.agy_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_server_requests();
            // Do NOT send `session/close` here: we immediately cold-resume the preserved
            // `native_session_id` via `session/load` on the restarted process.
            let _ = client.shutdown(Duration::from_secs(2));
        }
    }

    /// Gracefully closes and removes an idle ACP client subprocess after a committed multi-step
    /// config update while preserving SQLite persistence (`native_session_id`, `model_id`,
    /// `thinking_level`, `permission_mode`) and the committed in-memory config/catalog snapshots
    /// (`agy_config_options`, `agy_current_modes`, `agy_available_models`). Closing the idle
    /// process physically shuts down its stdout reader and event channel so late step-1
    /// intermediate `config_option_update` notifications can never arrive post-commit
    /// (`P1-R8-02`, `P1-R9`).
    ///
    /// Before closing/removing the client (`P1-R10-03`, `P1-R10-04`):
    /// 1) Refuses to recycle if any foreground turn, pending user interaction, pending server
    ///    request, or confirmed background activity (detached task, subagent, wake observer,
    ///    native `RUNNING` status, active delegation/watch) is active.
    /// 2) Non-blockingly drains (`try_recv`) queued events from the client's event receiver:
    ///    skips `ConfigUpdate` (and `ModeUpdate` only when `skip_mode_updates` is `true`) and
    ///    forwards every remaining independent event (such as an independent `current_mode_update`
    ///    received during a pure `model + thinking` update) in FIFO order to `handle_agy_event`.
    /// 3) Re-checks idle/background safety after draining so any newly arrived interaction or
    ///    background activity keeps the live client intact.
    ///
    /// Returns `true` when the idle client was recycled, or `false` if skipped / already absent.
    pub(super) fn recycle_idle_agy_client_preserving_committed_config(
        &mut self,
        local_tid: &str,
        skip_mode_updates: bool,
        now: i64,
    ) -> bool {
        let is_busy = |this: &Self| {
            this.active_agy_turns.contains_key(local_tid)
                || this
                    .pending_remote_acp_steer_replies
                    .keys()
                    .any(|(tid, _)| tid == local_tid)
                || this
                    .pending_agy_interactions
                    .values()
                    .any(|p| p.local_thread_id == local_tid)
                || this
                    .agy_clients
                    .get(local_tid)
                    .is_some_and(|c| c.pending_server_request_count() > 0)
                || this
                    .agy_aborted_prompt_ids
                    .get(local_tid)
                    .is_some_and(|ids| !ids.is_empty())
                || this
                    .agy_lifecycles
                    .get(local_tid)
                    .is_some_and(|q| q.queued_prompt_count() > 0)
                || this
                    .agy_inflight_tools_by_wire_id
                    .get(local_tid)
                    .is_some_and(|tools| !tools.is_empty())
                || this.has_active_agy_background_activity(local_tid, now)
        };
        if !self.agy_clients.contains_key(local_tid) {
            self.take_agy_pending_recycle_and_record_mode_restore(local_tid);
            return false;
        }
        if is_busy(self) {
            return false;
        }

        let mut pre_shutdown_events = Vec::new();
        if let Some(client) = self.agy_clients.get(local_tid) {
            let rx = client.event_receiver();
            while let Ok(ev) = rx.try_recv() {
                pre_shutdown_events.push(ev);
            }
        }
        for ev in pre_shutdown_events {
            match &ev {
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ConfigUpdate { .. },
                    ..
                } => continue,
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ModeUpdate { .. },
                    ..
                } if skip_mode_updates => continue,
                _ => {}
            }
            self.handle_agy_event(local_tid.to_string(), ev);
        }

        if !self.agy_clients.contains_key(local_tid) {
            self.take_agy_pending_recycle_and_record_mode_restore(local_tid);
            return false;
        }
        if is_busy(self) {
            return false;
        }

        // P1-R11-03: Shut down the idle client and join its reader thread BEFORE draining final
        // independent events so the reader thread cannot enqueue any additional frames after the
        // drain completes. Keep the client entry in `agy_clients` until final replay finishes so
        // handlers (e.g. skip-permissions `ModeUpdate` guard) can still read client metadata.
        let post_shutdown_events = if let Some(client) = self.agy_clients.get_mut(local_tid) {
            // Do NOT send `session/close`: keep `native_session_id` intact so the next prompt or
            // single-step update cleanly cold-resumes via `session/load`.
            let (drained, _) = client.shutdown_and_join_reader(Duration::from_secs(2));
            drained
        } else {
            return false;
        };
        for ev in post_shutdown_events {
            match &ev {
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ConfigUpdate { .. },
                    ..
                } => continue,
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ModeUpdate { .. },
                    ..
                } if skip_mode_updates => continue,
                // Filter out shutdown-induced transport closure and post-shutdown lifecycle events
                // so recycling never emits spurious disconnect errors or unanswerable prompts.
                AgyEvent::TransportClosed { .. }
                | AgyEvent::PromptCompleted { .. }
                | AgyEvent::PermissionRequested(_)
                | AgyEvent::ElicitationRequested(_) => continue,
                _ => {}
            }
            self.handle_agy_event(local_tid.to_string(), ev);
        }

        let harness = self
            .agy_clients
            .get(local_tid)
            .map(AgyClient::harness)
            .unwrap_or(HarnessKind::Agy);
        self.session_credentials
            .revoke_for_thread(local_tid, Some(harness));
        self.agy_session_ids.remove(local_tid);
        self.agy_aborted_prompt_ids.remove(local_tid);
        self.clear_pending_remote_acp_steer_replies(local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_lifecycles.remove(local_tid);
        self.take_agy_pending_recycle_and_record_mode_restore(local_tid);
        self.agy_clients.remove(local_tid);
        true
    }

    /// Returns the concrete default interaction mode for an ACP harness
    /// (`OpenCode -> "build"`, `Kilo -> "code"`, `Cline -> "act"`, `Agy/QwenCode/Omp -> "default"`),
    /// falling back to [`crate::model::AGY_MODE_DEFAULT`] (`P1-R17-03`).
    pub(super) fn default_mode_for_acp_harness(harness: HarnessKind) -> &'static str {
        crate::harness::acp_profile::AcpHarnessProfile::for_harness(harness)
            .and_then(|p| p.default_interaction_mode)
            .unwrap_or(crate::model::AGY_MODE_DEFAULT)
    }

    /// Resolves a thread's authoritative committed permission mode into a concrete non-empty mode
    /// string using its known `harness` (`meta.harness`) whenever SQLite `permission_mode` is
    /// `None`/blank (`P1-R17-03`).
    pub(super) fn resolve_committed_acp_mode(
        harness: HarnessKind,
        permission_mode: Option<&str>,
    ) -> String {
        permission_mode
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| Self::default_mode_for_acp_harness(harness).to_string())
    }

    /// Records the pre-resolved concrete committed execution mode snapshot in
    /// `agy_pending_mode_restore` without ever querying SQLite or re-inferring the harness
    /// (`P1-R14-03`, `P1-R15-03`, `P1-R16-03`, `P1-R17-03`).
    pub(super) fn record_agy_pending_mode_restore(
        &mut self,
        local_tid: &str,
        committed_mode: &str,
    ) {
        let trimmed = committed_mode.trim();
        if !trimmed.is_empty() {
            self.agy_pending_mode_restore
                .insert(local_tid.to_string(), trimmed.to_string());
        }
    }

    /// Removes `local_tid` from `agy_pending_recycle_threads` and, when the evicted client had
    /// `isolate_mode_updates == true` (meaning a rejected/409 or unrecycled request dispatched
    /// `session/set_mode` against the preserved `native_session_id`), records its pre-resolved
    /// concrete `committed_mode` snapshot directly in `agy_pending_mode_restore` without querying
    /// SQLite or looking up `agy_clients` (`P1-R14-03`, `P1-R16-03`, `P1-R17-03`).
    pub(super) fn take_agy_pending_recycle_and_record_mode_restore(&mut self, local_tid: &str) {
        if let Some(state) = self.agy_pending_recycle_threads.remove(local_tid)
            && state.isolate_mode_updates
            && let Some(committed_mode) = state.committed_mode
        {
            self.record_agy_pending_mode_restore(local_tid, &committed_mode);
        }
    }

    /// Marks `local_tid` as pending recycle for config-only isolation (`isolate_mode_updates ==
    /// false`), preserving any existing mode-isolation flag and `committed_mode` snapshot
    /// (`P1-R13-04`, `P1-R17-03`).
    pub(super) fn mark_agy_pending_recycle(
        &mut self,
        local_tid: &str,
        isolate_mode_updates: bool,
    ) {
        debug_assert!(
            !isolate_mode_updates,
            "isolate_mode_updates=true requires a pre-resolved concrete committed_mode via mark_agy_pending_recycle_with_committed_mode"
        );
        let state = self
            .agy_pending_recycle_threads
            .entry(local_tid.to_string())
            .or_default();
        state.isolate_mode_updates |= isolate_mode_updates;
    }

    /// Marks `local_tid` as pending recycle while preserving the pre-resolved concrete
    /// `committed_mode` snapshot whenever `isolate_mode_updates == true` (`P1-R13-04`,
    /// `P1-R16-03`, `P1-R17-03`).
    pub(super) fn mark_agy_pending_recycle_with_committed_mode(
        &mut self,
        local_tid: &str,
        isolate_mode_updates: bool,
        committed_mode: String,
    ) {
        let state = self
            .agy_pending_recycle_threads
            .entry(local_tid.to_string())
            .or_default();
        state.isolate_mode_updates |= isolate_mode_updates;
        if isolate_mode_updates {
            let trimmed = committed_mode.trim();
            if !trimmed.is_empty() {
                state.committed_mode = Some(trimmed.to_string());
            }
        }
    }

    /// Attempts to safely recycle a thread marked in `agy_pending_recycle_threads` once its
    /// background activity and foreground turns are idle (`P1-R12-01`, `P1-R12-02`, `P1-R12-03`,
    /// `P1-R13-04`).
    ///
    /// If a deferred local cross-family model switch was persisted to SQLite while background work
    /// kept the old-family client alive, also finalizes the cross-family native session reset once
    /// the old client is safely recycled so the next prompt starts cleanly in the target family.
    pub(super) fn try_recycle_pending_agy_client_if_idle(
        &mut self,
        local_tid: &str,
        now: i64,
    ) -> bool {
        let Some(isolate_mode_updates) = self
            .agy_pending_recycle_threads
            .get(local_tid)
            .map(|state| state.isolate_mode_updates)
        else {
            return false;
        };
        if !self.agy_clients.contains_key(local_tid) {
            self.take_agy_pending_recycle_and_record_mode_restore(local_tid);
            return false;
        }
        if self.has_active_agy_background_activity(local_tid, now) {
            return false;
        }
        let deferred_cross_family = {
            let saved_meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
            let is_agy_native = saved_meta
                .as_ref()
                .map(|m| m.harness.is_agy_native())
                .unwrap_or_else(|| self.acp_harness_for_thread(local_tid, now).is_agy_native());
            let saved_model = saved_meta
                .as_ref()
                .and_then(|m| m.model_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if is_agy_native
                && let Some(ref next_mid) = saved_model
                && let Some(live_family) = self.live_agy_session_family(local_tid, None)
            {
                let next_family = agy_model_family_for_model(Some(next_mid));
                if live_family != next_family
                    && self
                        .validate_agy_model_against_live_catalog(local_tid, next_mid)
                        .is_ok()
                {
                    let prev_model = self.live_agy_current_model(local_tid);
                    let prev_sid = self.agy_session_ids.get(local_tid).cloned().or_else(|| {
                        saved_meta
                            .as_ref()
                            .and_then(|m| m.native_session_id.clone())
                    });
                    Some((live_family, next_family, prev_model, next_mid.clone(), prev_sid))
                } else {
                    None
                }
            } else {
                None
            }
        };
        let recycled = self.recycle_idle_agy_client_preserving_committed_config(
            local_tid,
            isolate_mode_updates,
            now,
        );
        if recycled {
            if let Some((prev_family, next_family, prev_model, next_model, prev_sid)) =
                deferred_cross_family
            {
                self.reset_agy_native_session_for_model_family_switch(
                    local_tid,
                    prev_family,
                    next_family,
                    prev_model.as_deref(),
                    Some(next_model.as_str()),
                    prev_sid.as_deref(),
                    now,
                );
            }
            self.sample_and_emit_memory();
        }
        recycled
    }

    /// Predicts whether `apply_agy_config_overrides_with_options` would dispatch a `model` RPC
    /// followed by a `thought_level` RPC against the currently loaded ACP session (`P1-R9`).
    pub(super) fn would_send_multi_step_agy_config_rpcs(
        &self,
        local_tid: &str,
        desired_model: Option<&str>,
        desired_thinking: Option<ThinkingLevel>,
        require_confirmed_model_switch: bool,
        allow_cold_resume_empty_catalog: bool,
    ) -> bool {
        let Some(trimmed_mid) = desired_model.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        if desired_thinking.is_none() {
            return false;
        }
        let current_opts = self
            .agy_config_options
            .get(local_tid)
            .cloned()
            .unwrap_or_default();
        let model_opt = current_opts
            .iter()
            .find(|o| o.category.as_deref() == Some("model") || o.id == "model");
        let available_models: Vec<&str> = model_opt
            .map(|o| o.options.iter().map(|c| c.value.as_str()).collect())
            .unwrap_or_default();
        let client_pending_recycle = self.agy_pending_recycle_threads.contains_key(local_tid);
        if !available_models.is_empty() {
            let Some((cfg_id, target_val)) =
                resolve_agy_model_config_target(&current_opts, trimmed_mid)
            else {
                return false;
            };
            let prev_val = current_opts
                .iter()
                .find(|o| o.id == cfg_id)
                .map(|o| o.current_value.trim())
                .filter(|s| !s.is_empty());
            client_pending_recycle || prev_val != Some(target_val.as_str())
        } else {
            let reported_current = self.live_agy_current_model(local_tid);
            let explicit_model_conflict = reported_current
                .as_deref()
                .is_some_and(|actual| actual != trimmed_mid);
            if require_confirmed_model_switch || explicit_model_conflict {
                (client_pending_recycle || reported_current.as_deref() != Some(trimmed_mid))
                    && !(reported_current.is_none()
                        && allow_cold_resume_empty_catalog
                        && model_opt.is_none())
            } else {
                false
            }
        }
    }

    /// Keeps cached in-memory `agy_config_options` current values aligned with SQLite when a
    /// subsequent offline config update commits while no ACP client process is running.
    pub(super) fn sync_cached_agy_config_options_after_offline_commit(
        &mut self,
        local_tid: &str,
        model_id: Option<&str>,
        thinking_level: Option<ThinkingLevel>,
    ) {
        let Some(opts) = self.agy_config_options.get_mut(local_tid) else {
            return;
        };
        if let Some(next_model) = model_id.map(str::trim).filter(|s| !s.is_empty())
            && let Some((cfg_id, target_val)) = resolve_agy_model_config_target(opts, next_model)
            && let Some(model_opt) = opts.iter_mut().find(|o| o.id == cfg_id)
        {
            model_opt.current_value = target_val;
        }
        if let Some(next_thinking) = thinking_level
            && let Some((cfg_id, target_val)) =
                resolve_agy_thought_level_target(opts, next_thinking)
            && let Some(thought_opt) = opts.iter_mut().find(|o| o.id == cfg_id)
        {
            thought_opt.current_value = target_val;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_agy_client_for_thread_inner(
        &mut self,
        local_tid: &str,
        workspace_id: &str,
        target_model_override: Option<&str>,
        submitted_at: Option<Instant>,
        skip_permissions_override: Option<bool>,
        mode_probe_defer_side_effects: bool,
        verify_cold_resume_config: Option<(Option<&str>, Option<ThinkingLevel>)>,
        now: i64,
    ) -> Result<AgyEnsureOutcome, HarnessError> {
        if self
            .agy_lifecycles
            .get(local_tid)
            .is_some_and(ProcessLifecycleQueue::is_reclaiming)
        {
            return Err(HarnessError::new(
                "agy 空闲回收正在进行中，等待旧进程完全退出后再操作",
            ));
        }
        let saved_meta = self.db.get_thread_metadata(local_tid, now).ok().flatten();
        let harness = saved_meta
            .as_ref()
            .map(|m| m.harness)
            .filter(|h| h.is_acp())
            .unwrap_or(HarnessKind::Agy);
        let is_agy_native = harness.is_agy_native();
        let harness_label = harness.label();
        let mut saved_native_session_id = saved_meta
            .as_ref()
            .and_then(|m| m.native_session_id.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let saved_mode = saved_meta
            .as_ref()
            .and_then(|m| m.permission_mode.as_deref())
            .map(|raw| {
                if is_agy_native {
                    AgyModeOption::normalize_mode_id(raw)
                } else {
                    raw.trim().to_string()
                }
            })
            .filter(|s| !s.is_empty());
        let saved_is_skip_permissions = is_agy_native
            && saved_mode
                .as_deref()
                .is_some_and(AgyModeOption::is_dangerously_skip_permissions_mode_id);
        let require_skip_permissions = if is_agy_native {
            skip_permissions_override.unwrap_or(saved_is_skip_permissions)
        } else {
            false
        };
        let saved_model_id = saved_meta
            .as_ref()
            .and_then(|m| m.model_id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let explicit_target_model = target_model_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let target_model_id = explicit_target_model
            .clone()
            .or_else(|| saved_model_id.clone());
        let target_family = agy_model_family_for_model(target_model_id.as_deref());
        let mut reset_for_model_family = false;
        let mut deferred_model_family_reset: Option<DeferredAgyModelFamilyReset> = None;
        let mut deferred_permission_restart: Option<DeferredAgyPermissionRestart> = None;

        let existing_live = self
            .agy_clients
            .get(local_tid)
            .zip(self.agy_session_ids.get(local_tid))
            .map(|(client, sid)| (client.launched_with_skip_permissions(), sid.clone()));

        if let Some((launched_with_skip, sid)) = existing_live {
            // Never kill or mutate an active turn, pending user interaction, or confirmed
            // background activity mid-flight: under remote deferred mode probing (`P1-R8-01`,
            // `P1-R10-03`), reject immediately before any fast-path reuse or restart; for local
            // foreground flows, keep reusing the live client cleanly until idle.
            let has_active_foreground = self.active_agy_turns.contains_key(local_tid)
                || self
                    .pending_agy_interactions
                    .values()
                    .any(|p| p.local_thread_id == local_tid);
            if mode_probe_defer_side_effects
                && (has_active_foreground || self.has_active_agy_background_activity(local_tid, now))
            {
                return Err(HarnessError::new(format!(
                    "{harness_label} 当前会话正在运行回合、存在待处理用户交互或后台活动，无法立即更新会话配置或执行模式"
                )));
            }
            let live_family = self
                .live_agy_session_family(local_tid, saved_model_id.as_deref())
                .unwrap_or(AgyModelFamily::Other);
            let crosses_model_family =
                is_agy_native && target_model_id.is_some() && live_family != target_family;
            if launched_with_skip == require_skip_permissions && !crosses_model_family {
                self.touch_agy_activity(local_tid);
                return Ok(AgyEnsureOutcome {
                    session_id: sid,
                    cold_resumed: false,
                    reset_for_model_family: false,
                    spawned_new_client: false,
                    needs_reset_to_default_for_skip: false,
                    deferred_commit: None,
                });
            }
            if has_active_foreground {
                self.touch_agy_activity(local_tid);
                return Ok(AgyEnsureOutcome {
                    session_id: sid,
                    cold_resumed: false,
                    reset_for_model_family: false,
                    spawned_new_client: false,
                    needs_reset_to_default_for_skip: false,
                    deferred_commit: None,
                });
            }
            if self.acp_factory_for(harness).is_none() {
                return Err(HarnessError::new(format!("{harness_label} ACP 适配器未启用")));
            }
            if crosses_model_family {
                // P1-R12-03 (Path B): Never kill a live ACP client running confirmed background
                // tasks, subagents, wake observers, or delegations to perform a cross-family
                // native session reset. Reject cleanly so background work & trackers stay alive,
                // and allow the normal cross-family reset once background activity ends.
                if self.has_active_agy_background_activity(local_tid, now) {
                    return Err(HarnessError::new(format!(
                        "{harness_label} 当前会话有后台任务、子代理或唤醒监听运行中，暂不能跨模型族切换会话，请等待后台任务结束后重试"
                    )));
                }
                if let Some(ref next_mid) = target_model_id {
                    self.validate_agy_model_against_live_catalog(local_tid, next_mid)?;
                }
                let prev_model = self
                    .live_agy_current_model(local_tid)
                    .or_else(|| saved_model_id.clone());
                if mode_probe_defer_side_effects {
                    // P1-R4-02: Shut down the idle process WITHOUT `session/close` and defer
                    // DB `native_session_id` reset, `native_epoch` advance, `NativeSessionUpdated`,
                    // journal write, and `agy_pending_mode_restore` removal until `session/set_mode`
                    // succeeds.
                    self.shutdown_agy_client_for_permission_restart(local_tid);
                    deferred_model_family_reset = Some(DeferredAgyModelFamilyReset {
                        previous_family: live_family,
                        next_family: target_family,
                        previous_model: prev_model,
                        next_model: target_model_id.clone(),
                        previous_native_sid: Some(sid),
                    });
                } else {
                    self.reset_agy_native_session_for_model_family_switch(
                        local_tid,
                        live_family,
                        target_family,
                        prev_model.as_deref(),
                        target_model_id.as_deref(),
                        Some(sid.as_str()),
                        now,
                    );
                }
                saved_native_session_id = None;
                reset_for_model_family = true;
            } else if mode_probe_defer_side_effects {
                // P1-R4-02: Defer DB native_session binding and `agy.session.permission_restart`
                // journal until `session/set_mode` succeeds on the restarted process.
                let restart_sid = saved_native_session_id
                    .clone()
                    .unwrap_or_else(|| sid.clone());
                saved_native_session_id = Some(restart_sid.clone());
                self.shutdown_agy_client_for_permission_restart(local_tid);
                deferred_permission_restart = Some(DeferredAgyPermissionRestart {
                    native_session_id: restart_sid,
                    previous_skip_permissions: launched_with_skip,
                    require_skip_permissions,
                });
            } else {
                if saved_native_session_id.is_none() {
                    let _ = self
                        .db
                        .update_thread_native_session(local_tid, Some(&sid), now);
                    saved_native_session_id = Some(sid.clone());
                }
                self.shutdown_agy_client_for_permission_restart(local_tid);
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "agy.session.permission_restart",
                    &serde_json::json!({
                        "native_session_id": saved_native_session_id.as_deref().unwrap_or(sid.as_str()),
                        "previous_skip_permissions": launched_with_skip,
                        "require_skip_permissions": require_skip_permissions,
                    })
                    .to_string(),
                    now,
                );
            }
        } else if is_agy_native
            && saved_native_session_id.is_some()
            && agy_model_switch_crosses_family(
                saved_model_id.as_deref(),
                explicit_target_model.as_deref(),
            )
        {
            if self.acp_factory_for(harness).is_none() {
                return Err(HarnessError::new(format!("{harness_label} ACP 适配器未启用")));
            }
            let prev_family = agy_model_family_for_model(saved_model_id.as_deref());
            if mode_probe_defer_side_effects {
                // P1-R4-02: Cold cross-family switch also defers DB reset, epoch advance,
                // journal, events, and `agy_pending_mode_restore` removal until `session/set_mode`
                // succeeds.
                deferred_model_family_reset = Some(DeferredAgyModelFamilyReset {
                    previous_family: prev_family,
                    next_family: target_family,
                    previous_model: saved_model_id.clone(),
                    next_model: explicit_target_model.clone(),
                    previous_native_sid: saved_native_session_id.clone(),
                });
            } else {
                self.reset_agy_native_session_for_model_family_switch(
                    local_tid,
                    prev_family,
                    target_family,
                    saved_model_id.as_deref(),
                    explicit_target_model.as_deref(),
                    saved_native_session_id.as_deref(),
                    now,
                );
            }
            saved_native_session_id = None;
            reset_for_model_family = true;
        }
        let Some(factory) = self.acp_factory_for(harness).cloned() else {
            return Err(HarnessError::new(format!("{harness_label} ACP 适配器未启用")));
        };

        let cwd_str = self
            .db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| self.db.get_project_path(workspace_id).ok().flatten())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| ".".to_string())
            });

        let session_env = self.build_session_control_env(local_tid, harness);
        let req = AgySessionLaunchRequest {
            local_thread_id: local_tid.to_string(),
            cwd: Some(PathBuf::from(&cwd_str)),
            env: session_env,
            require_skip_permissions,
        };
        let mut client = match factory(&req) {
            Ok(client) => client,
            Err(err) => {
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(harness));
                return Err(err);
            }
        };
        let init_res = match client.initialize() {
            Ok(init) => init,
            Err(err) => {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(harness));
                return Err(err);
            }
        };

        let additional_dirs = if client.profile().supports_agy_gemini_rules {
            resolve_agy_additional_dirs_for_model(target_model_id.as_deref())
        } else {
            Vec::new()
        };
        let is_cold_resume = saved_native_session_id.is_some();
        // WO-160 P0: NEVER send `_meta.antigravity.systemPrompt.append` on Agy session/load or
        // session/new (triggers 4x custom agent quota billing).
        // WO-175: Isolate Gemini-family rules strictly via native `additionalDirectories` (agy only).
        let mut open_res = if let Some(ref saved_sid) = saved_native_session_id {
            match client.session_load(saved_sid, &cwd_str, &additional_dirs) {
                Ok(res) => {
                    if res.session_id.trim() != saved_sid {
                        let got = res.session_id.clone();
                        let _ = client.shutdown(Duration::from_secs(2));
                        self.session_credentials
                            .revoke_for_thread(local_tid, Some(harness));
                        return Err(HarnessError::new(format!(
                            "{harness_label} session/load 冷续返回的 sessionId 不匹配（期望 '{saved_sid}'，实际 '{got}'）"
                        )));
                    }
                    res
                }
                Err(err) => {
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(harness));
                    return Err(err);
                }
            }
        } else {
            match client.session_new(&cwd_str, &additional_dirs) {
                Ok(res) => res,
                Err(err) => {
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(harness));
                    return Err(err);
                }
            }
        };

        let mut deferred_events = Vec::new();
        // P1-R15-04: Capture `currentModeId` explicitly returned by the formal `session/load` /
        // `session/new` RPC response BEFORE applying pre-response historical `ModeUpdate`
        // fallback so forced `agy_pending_mode_restore` recovery NEVER trusts historical
        // `ModeUpdate` replay to skip `session/set_mode`.
        let formal_response_current_mode = open_res
            .modes
            .as_ref()
            .and_then(|m| m.current_mode_id.as_deref())
            .map(|raw| {
                if is_agy_native {
                    AgyModeOption::normalize_mode_id(raw)
                } else {
                    raw.trim().to_string()
                }
            })
            .filter(|s| !s.is_empty());
        let response_has_current_mode = formal_response_current_mode.is_some();
        let response_has_config_or_model = !open_res.config_options.is_empty()
            || open_res
                .current_model_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        for ev in std::mem::take(&mut open_res.retained_events) {
            match ev {
                // A plan replayed by session/load belongs to a previous prompt.
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::Plan { .. },
                    ..
                } if is_cold_resume => {}
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ConfigUpdate { config_options },
                    ..
                } => {
                    // P1-R14-01: Formal `session/load` / `session/new` RPC response `configOptions`
                    // or `currentModelId` is authoritative over pre-response historical
                    // `ConfigUpdate` notifications; only fall back to retained `ConfigUpdate`
                    // when the RPC response omitted both.
                    if !config_options.is_empty() && !response_has_config_or_model {
                        open_res.config_options = config_options;
                    }
                }
                AgyEvent::SessionUpdate {
                    update: AgySessionUpdate::ModeUpdate { current_mode_id },
                    ..
                } if !current_mode_id.trim().is_empty() => {
                    // V3-09: `session/load` / `session/new` RPC response `modes.currentModeId` is
                    // authoritative over replayed historical mode notifications. Only fall back to
                    // retained `ModeUpdate` when the open response omitted `currentModeId`.
                    if !response_has_current_mode {
                        if let Some(ref mut modes) = open_res.modes {
                            modes.current_mode_id = Some(current_mode_id);
                        } else {
                            open_res.modes = Some(AgyModesState {
                                current_mode_id: Some(current_mode_id),
                                available_modes: Vec::new(),
                            });
                        }
                    }
                }
                other => deferred_events.push(other),
            }
        }

        let sid = open_res.session_id.trim().to_string();
        if sid.is_empty() {
            let _ = client.cancel_all_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(2));
            self.session_credentials
                .revoke_for_thread(local_tid, Some(harness));
            return Err(HarnessError::new("agy ACP 返回了空的 sessionId"));
        }

        // P1-R13-01 / P1-R14-02 / P1-R15-02: When verifying a second cold-resume after
        // pre-send multi-step config adjustment, verify explicit `config_options` /
        // `current_model_id` BEFORE any DB writes, mode updates, event emissions, client
        // registration, or `deferred_events` interaction replay; on conflict, cancel pending
        // bidirectional server requests and tear down the temporary client cleanly with ZERO
        // orphaned `pending_agy_interactions`, ZERO SQLite interaction writes, and ZERO
        // `InteractionRequested` events.
        if let Some((expected_model, expected_thinking)) = verify_cold_resume_config {
            let re_opts = open_res.config_options.as_slice();
            let re_avail = open_res.available_models.as_slice();
            let re_reported_model = open_res
                .current_model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if !re_opts.is_empty() || re_reported_model.is_some() {
                let (_, _, actual_model, actual_thinking) =
                    project_acp_config_options(harness, re_opts, re_avail, re_reported_model);
                let mut conflict_err = None;
                if let Some(target_mid) = expected_model
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && let Some(ref actual_mid) = actual_model
                {
                    let expected_mid =
                        resolve_agy_model_config_target(re_opts, target_mid).map(|(_, v)| v);
                    let model_matches = actual_mid == target_mid
                        || expected_mid.as_deref() == Some(actual_mid.as_str());
                    if !model_matches {
                        conflict_err = Some(format!(
                            "{harness_label} 多步配置调整回收后重新冷恢复的会话实际模型 '{actual_mid}' 与目标模型 '{target_mid}' 不一致，已中止发送"
                        ));
                    }
                }
                if conflict_err.is_none()
                    && let Some(target_lvl) = expected_thinking
                    && let Some(actual_raw) = re_opts
                        .iter()
                        .find(|o| {
                            o.id == "thought_level"
                                || o.category.as_deref() == Some("thought_level")
                        })
                        .map(|o| o.current_value.trim())
                        .filter(|s| !s.is_empty())
                {
                    let expected_thought =
                        resolve_agy_thought_level_target(re_opts, target_lvl).map(|(_, v)| v);
                    let thought_matches = actual_thinking == Some(target_lvl)
                        || expected_thought
                            .as_deref()
                            .is_some_and(|exp| actual_raw.eq_ignore_ascii_case(exp));
                    if !thought_matches {
                        let actual_display = actual_thinking
                            .map(ThinkingLevel::code)
                            .unwrap_or(actual_raw);
                        conflict_err = Some(format!(
                            "{harness_label} 多步配置调整回收后重新冷恢复的会话实际思考档位 '{actual_display}' 与目标档位 '{}' 不一致，已中止发送",
                            target_lvl.code(),
                        ));
                    }
                }
                if let Some(err_msg) = conflict_err {
                    let _ = client.cancel_all_pending_server_requests();
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(harness));
                    return Err(HarnessError::new(err_msg));
                }
            }
        }

        // P1-R14-03 / P1-R15-04: When a prior mode-dirty client was recycled/torn down while
        // preserving `native_session_id`, `agy_pending_mode_restore` holds the committed SQLite
        // mode (including `"default"`). On normal cold resume, restore that committed mode via
        // `session/set_mode` BEFORE any DB/event side effects; skip `session/set_mode` ONLY when
        // the formal `session/load` RPC response explicitly reported `target_mode` (never trusting
        // pre-response historical `ModeUpdate` replay). If restoration fails, tear down the newly
        // spawned client, preserve `agy_pending_mode_restore`, and abort so the rejected mode
        // never takes effect or emits `SessionModeUpdated`.
        let default_mode_id = client
            .profile()
            .default_interaction_mode
            .unwrap_or(crate::model::AGY_MODE_DEFAULT);
        let mut forced_mode_restored: Option<(String, Option<String>)> = None;
        if is_cold_resume
            && skip_permissions_override.is_none()
            && !mode_probe_defer_side_effects
            && let Some(raw_restore) = self.agy_pending_mode_restore.get(local_tid).cloned()
        {
            let target_mode = if is_agy_native {
                AgyModeOption::normalize_mode_id(&raw_restore)
            } else {
                raw_restore.trim().to_string()
            };
            if target_mode.is_empty() {
                self.agy_pending_mode_restore.remove(local_tid);
            } else {
                let formal_reported_matches_target = formal_response_current_mode
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case(&target_mode));
                let is_skip_target = is_agy_native
                    && AgyModeOption::is_dangerously_skip_permissions_mode_id(&target_mode);
                let formal_reported_is_default_or_skip = formal_response_current_mode
                    .as_deref()
                    .is_some_and(|m| {
                        m.eq_ignore_ascii_case(default_mode_id)
                            || AgyModeOption::is_dangerously_skip_permissions_mode_id(m)
                    });
                let will_send_restore_rpc = if is_skip_target {
                    !formal_reported_is_default_or_skip
                        || client.will_send_rpc_for_session_set_mode(&target_mode)
                } else {
                    !formal_reported_matches_target
                        && client.will_send_rpc_for_session_set_mode(&target_mode)
                };
                let restore_res: Result<(), HarnessError> = if will_send_restore_rpc {
                    let _mode_suppress_guard = client.suppress_mode_updates();
                    deferred_events.extend(client.drain_queued_events_excluding_mode_updates());
                    let res = if is_skip_target {
                        if !formal_reported_is_default_or_skip {
                            client
                                .session_set_mode(&sid, crate::model::AGY_MODE_DEFAULT)
                                .and_then(|_| {
                                    client.session_set_mode(
                                        &sid,
                                        crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
                                    )
                                })
                                .map(|_| ())
                        } else {
                            client
                                .session_set_mode(
                                    &sid,
                                    crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
                                )
                                .map(|_| ())
                        }
                    } else {
                        client.session_set_mode(&sid, &target_mode).map(|_| ())
                    };
                    if res.is_ok() {
                        deferred_events
                            .extend(client.drain_queued_events_excluding_mode_updates());
                    }
                    res
                } else if is_skip_target {
                    // P1-R17-01 (Path B): Agy launch-arg skip-permissions mode when the adapter
                    // does not advertise a native skip mode ID and `session/load` already reported
                    // default/skip sends ZERO RPCs — never activate `_mode_suppress_guard` or
                    // drain/discard queued independent `ModeUpdate` notifications.
                    client
                        .session_set_mode(
                            &sid,
                            crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
                        )
                        .map(|_| ())
                } else {
                    Ok(())
                };
                if let Err(err) = restore_res {
                    let _ = client.cancel_all_pending_server_requests();
                    let _ = client.shutdown(Duration::from_secs(2));
                    self.session_credentials
                        .revoke_for_thread(local_tid, Some(harness));
                    return Err(HarnessError::new(format!(
                        "{harness_label} 冷恢复会话后将执行模式恢复为 '{target_mode}' 失败（会话当前模式：{}）：{}",
                        formal_response_current_mode
                            .as_deref()
                            .unwrap_or("unknown"),
                        clean_diagnostic(&err.message),
                    )));
                }
                self.agy_pending_mode_restore.remove(local_tid);
                if let Some(ref mut modes) = open_res.modes {
                    modes.current_mode_id = Some(target_mode.clone());
                } else {
                    open_res.modes = Some(AgyModesState {
                        current_mode_id: Some(target_mode.clone()),
                        available_modes: Vec::new(),
                    });
                }
                if let Some(mode_opt) = open_res
                    .config_options
                    .iter_mut()
                    .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
                {
                    mode_opt.current_value = target_mode.clone();
                }
                forced_mode_restored = Some((target_mode, formal_response_current_mode));
            }
        }

        let resume_latency_ms = if is_cold_resume {
            Some(submitted_at.map_or(0, |t| t.elapsed().as_millis() as u64))
        } else {
            None
        };

        if !mode_probe_defer_side_effects {
            let _ = self
                .db
                .update_thread_native_session(local_tid, Some(&sid), now);
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.session.bound",
                &serde_json::json!({
                    "native_session_id": sid,
                    "cold_resumed": is_cold_resume,
                    "resume_latency_ms": resume_latency_ms,
                })
                .to_string(),
                now,
            );
            self.emit(CoreEvent::NativeSessionUpdated {
                thread_id: local_tid.to_string(),
                native_session_id: Some(sid.clone()),
            });
        }

        let (current_model, current_thinking) = if mode_probe_defer_side_effects {
            let (_, _, current_model, current_thinking) = project_acp_config_options(
                harness,
                &open_res.config_options,
                &open_res.available_models,
                open_res.current_model_id.as_deref(),
            );
            (current_model, current_thinking)
        } else {
            self.emit_acp_catalog(
                harness,
                &open_res.config_options,
                &open_res.available_models,
                open_res.current_model_id.as_deref(),
            )
        };
        // P1-R5-01: Record `acp_reported_model` and `opened_model_family` strictly from ACP's
        // actual reported `current_model` (NEVER optimistically from `target_model_id`), updating
        // `opened_model_family` only after a real ACP model switch is confirmed.
        if let Some(ref actual_model) = current_model {
            client.set_acp_reported_model(Some(actual_model));
        }
        if is_agy_native
            && let Some(ref actual_model) = current_model
        {
            let actual_family = agy_model_family_for_model(Some(actual_model));
            // P1-R6-03: In remote deferred/strict mode, if cold-resuming a persisted native
            // session reveals an actual model family conflicting with the target model family,
            // abort immediately and tear down this temporary client with ZERO DB, epoch,
            // `agy_pending_mode_restore`, journal, or event side effects.
            if mode_probe_defer_side_effects
                && is_cold_resume
                && let Some(ref expected_target) = explicit_target_model
                && actual_family != target_family
            {
                let _ = client.shutdown(Duration::from_secs(2));
                self.session_credentials
                    .revoke_for_thread(local_tid, Some(harness));
                return Err(HarnessError::new(format!(
                    "{harness_label} 冷恢复会话实际模型 '{actual_model}'（族：{}）与目标模型 '{expected_target}'（族：{}）冲突，已中止本次配置更新以保持原会话状态",
                    actual_family.code(),
                    target_family.code(),
                )));
            }
            client.set_opened_model_family(actual_family);
        }
        let saved_config_was_empty = saved_meta
            .as_ref()
            .is_some_and(|m| m.model_id.is_none() && m.thinking_level.is_none());
        if !mode_probe_defer_side_effects && saved_config_was_empty {
            self.sync_agy_thread_config_from_options(
                local_tid,
                current_model,
                current_thinking,
                now,
            );
        }

        let prepared_available_modes = if is_agy_native
            && let Some(ref modes) = open_res.modes
            && !modes.available_modes.is_empty()
        {
            AgyModeOption::ensure_dangerously_skip_permissions(
                modes
                    .available_modes
                    .iter()
                    .map(AgyModeEntry::to_mode_option)
                    .collect(),
            )
        } else {
            Vec::new()
        };
        if !mode_probe_defer_side_effects && !prepared_available_modes.is_empty() {
            self.emit(CoreEvent::AgyModesLoaded {
                modes: prepared_available_modes.clone(),
            });
        }

        let reported_mode = open_res
            .modes
            .as_ref()
            .and_then(|m| m.current_mode_id.as_deref())
            .map(|raw| {
                if is_agy_native {
                    AgyModeOption::normalize_mode_id(raw)
                } else {
                    raw.trim().to_string()
                }
            })
            .filter(|s| !s.is_empty());
        if let Some(ref mode) = reported_mode {
            client.set_acp_reported_mode(Some(mode));
        }
        let reported_is_default_or_none = reported_mode
            .as_deref()
            .is_none_or(|m| m.eq_ignore_ascii_case(default_mode_id));

        let mut needs_reset_to_default_for_skip = false;
        if let Some((confirmed, prev_reported)) = forced_mode_restored {
            self.agy_current_modes
                .insert(local_tid.to_string(), confirmed.clone());
            if prev_reported
                .as_deref()
                .is_none_or(|m| !m.eq_ignore_ascii_case(&confirmed))
            {
                let _ = self.db.append_journal_event(
                    Some(local_tid),
                    "agy.mode.restored",
                    &serde_json::json!({
                        "mode_id": confirmed,
                        "reported_mode": prev_reported,
                    })
                    .to_string(),
                    now,
                );
            }
            self.emit(CoreEvent::SessionModeUpdated {
                thread_id: local_tid.to_string(),
                mode_id: confirmed,
            });
        } else if let Some(explicit_skip) = skip_permissions_override {
            // Caller (`SetAgySessionMode` / remote `update_thread_config`) is explicitly
            // transitioning the session mode right after this ensure returns; never re-apply stale
            // persisted mode over the transition.
            if explicit_skip {
                // Switching INTO skip-permissions: if `session/load` carried over a non-default
                // ACP mode (such as `plan`), reset ACP back to `default` so full-access works cleanly.
                let acp_is_plan = client
                    .acp_reported_mode()
                    .as_deref()
                    .map(AgyModeOption::normalize_mode_id)
                    .is_some_and(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_PLAN));
                if (!reported_is_default_or_none || acp_is_plan)
                    && !reported_mode
                        .as_deref()
                        .is_some_and(AgyModeOption::is_dangerously_skip_permissions_mode_id)
                {
                    if mode_probe_defer_side_effects {
                        // P1-R10-01: Defer `session_set_mode(default)` until after the outer
                        // pre-mutation 409 bidirectional-interaction guard passes.
                        needs_reset_to_default_for_skip = true;
                    } else {
                        let _ = client.session_set_mode(&sid, crate::model::AGY_MODE_DEFAULT);
                    }
                }
            } else if !mode_probe_defer_side_effects
                && let Some(confirmed) = reported_mode
            {
                self.agy_current_modes
                    .insert(local_tid.to_string(), confirmed);
            }
        } else if let Some(ref persisted_mode) = saved_mode {
            if is_agy_native
                && AgyModeOption::is_dangerously_skip_permissions_mode_id(persisted_mode)
            {
                // Case A (WO-026): persisted local `--dangerously-skip-permissions` mode.
                // Never downgrade back to `"default"` when `session/load` / `session/new` reports default.
                if reported_is_default_or_none
                    || reported_mode
                        .as_deref()
                        .is_some_and(AgyModeOption::is_dangerously_skip_permissions_mode_id)
                {
                    let _ = client.session_set_mode(
                        &sid,
                        crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS,
                    );
                    let confirmed = crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string();
                    self.agy_current_modes
                        .insert(local_tid.to_string(), confirmed.clone());
                    let _ = self.db.append_journal_event(
                        Some(local_tid),
                        "agy.mode.restored",
                        &serde_json::json!({
                            "mode_id": confirmed,
                            "launched_with_skip_permissions": client.launched_with_skip_permissions(),
                            "reported_mode": reported_mode,
                        })
                        .to_string(),
                        now,
                    );
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: local_tid.to_string(),
                        mode_id: confirmed,
                    });
                } else if let Some(acp_mode) = reported_mode {
                    self.agy_current_modes
                        .insert(local_tid.to_string(), acp_mode.clone());
                    let _ = self
                        .db
                        .update_thread_permission_mode(local_tid, Some(&acp_mode), now);
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: local_tid.to_string(),
                        mode_id: acp_mode,
                    });
                }
            } else if !persisted_mode.eq_ignore_ascii_case(default_mode_id) {
                // Case B (WO-026 / WO-205): persisted non-default ACP mode.
                // Compare against `profile.default_interaction_mode` (`default_mode_id`) so
                // non-Agy ACP harnesses do not redundantly call `session_set_mode` on their default mode.
                if reported_is_default_or_none {
                    match client.session_set_mode(&sid, persisted_mode) {
                        Ok(_) => {
                            let confirmed = persisted_mode.clone();
                            self.agy_current_modes
                                .insert(local_tid.to_string(), confirmed.clone());
                            let _ = self.db.append_journal_event(
                                Some(local_tid),
                                "agy.mode.restored",
                                &serde_json::json!({
                                    "mode_id": confirmed,
                                    "reported_mode": reported_mode,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit(CoreEvent::SessionModeUpdated {
                                thread_id: local_tid.to_string(),
                                mode_id: confirmed,
                            });
                        }
                        Err(err) => {
                            let _ = self.db.append_journal_event(
                                Some(local_tid),
                                "agy.mode.restore_failed",
                                &serde_json::json!({
                                    "desired_mode": persisted_mode,
                                    "fallback_mode": reported_mode,
                                    "error": clean_diagnostic(&err.message),
                                })
                                .to_string(),
                                now,
                            );
                            if let Some(fallback) = reported_mode {
                                self.agy_current_modes
                                    .insert(local_tid.to_string(), fallback.clone());
                                let _ = self.db.update_thread_permission_mode(
                                    local_tid,
                                    Some(&fallback),
                                    now,
                                );
                                self.emit(CoreEvent::SessionModeUpdated {
                                    thread_id: local_tid.to_string(),
                                    mode_id: fallback,
                                });
                            }
                        }
                    }
                } else if let Some(acp_mode) = reported_mode {
                    // ACP authoritatively reported a specific non-default mode (e.g. external switch).
                    self.agy_current_modes
                        .insert(local_tid.to_string(), acp_mode.clone());
                    if !acp_mode.eq_ignore_ascii_case(persisted_mode) {
                        let _ = self
                            .db
                            .update_thread_permission_mode(local_tid, Some(&acp_mode), now);
                    }
                    self.emit(CoreEvent::SessionModeUpdated {
                        thread_id: local_tid.to_string(),
                        mode_id: acp_mode,
                    });
                }
            } else if let Some(confirmed) = reported_mode {
                // Case C: persisted mode is `"default"`.
                self.agy_current_modes
                    .insert(local_tid.to_string(), confirmed.clone());
                self.emit(CoreEvent::SessionModeUpdated {
                    thread_id: local_tid.to_string(),
                    mode_id: confirmed,
                });
            }
        } else if let Some(confirmed) = reported_mode {
            // Case C: no persisted mode yet.
            self.agy_current_modes
                .insert(local_tid.to_string(), confirmed.clone());
            self.emit(CoreEvent::SessionModeUpdated {
                thread_id: local_tid.to_string(),
                mode_id: confirmed,
            });
        }

        let deferred_config_options = if mode_probe_defer_side_effects {
            open_res.config_options.clone()
        } else {
            Vec::new()
        };
        let deferred_available_models = if mode_probe_defer_side_effects {
            open_res.available_models.clone()
        } else {
            Vec::new()
        };
        self.agy_prompt_image_support
            .insert(local_tid.to_string(), init_res.supports_image_prompt);
        self.agy_config_options
            .insert(local_tid.to_string(), open_res.config_options);
        self.agy_available_models
            .insert(local_tid.to_string(), open_res.available_models);
        self.agy_session_ids
            .insert(local_tid.to_string(), sid.clone());
        self.agy_pending_recycle_threads.remove(local_tid);
        self.agy_clients.insert(local_tid.to_string(), client);
        // WO-026 DB-persisted `permission_mode` (`saved_mode`) always takes precedence;
        // only fall back to in-memory `agy_pending_mode_restore` when no DB mode is persisted.
        // P1-R4-02: Never consume `agy_pending_mode_restore` or emit `SessionModeUpdated` while
        // `mode_probe_defer_side_effects` is active.
        if !mode_probe_defer_side_effects
            && let Some(preserved_mode) = self.agy_pending_mode_restore.remove(local_tid)
            && saved_mode.is_none()
        {
            let trimmed_preserved = preserved_mode.trim().to_string();
            let already_same = self
                .agy_current_modes
                .get(local_tid)
                .is_some_and(|m| m.eq_ignore_ascii_case(&trimmed_preserved));
            if !trimmed_preserved.is_empty()
                && !already_same
                && let Some(live_client) = self.agy_clients.get(local_tid)
                && live_client.session_set_mode(&sid, &trimmed_preserved).is_ok()
            {
                self.agy_current_modes
                    .insert(local_tid.to_string(), trimmed_preserved.clone());
                self.emit(CoreEvent::SessionModeUpdated {
                    thread_id: local_tid.to_string(),
                    mode_id: trimmed_preserved,
                });
            }
        }
        self.agy_lifecycles
            .entry(local_tid.to_string())
            .or_default()
            .mark_active();
        self.agy_last_activity_at.insert(
            local_tid.to_string(),
            reclaim::SessionIdleTimer::new(
                Instant::now(),
                saved_meta
                    .as_ref()
                    .is_some_and(ThreadSummary::is_child_thread),
            ),
        );
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);

        let deferred_commit = if mode_probe_defer_side_effects {
            Some(DeferredAgyEnsureCommit {
                harness,
                is_agy_native,
                session_id: sid.clone(),
                cold_resumed: is_cold_resume,
                resume_latency_ms,
                config_options: deferred_config_options,
                available_models: deferred_available_models,
                current_model_id: open_res.current_model_id,
                available_modes: prepared_available_modes,
                saved_config_was_empty,
                deferred_model_family_reset,
                deferred_permission_restart,
                deferred_events,
            })
        } else {
            if is_agy_native {
                self.init_agy_background(local_tid, &sid, is_cold_resume);
            }

            if let Some(latency_ms) = resume_latency_ms {
                self.last_agy_resume_latency_ms = Some(latency_ms);
                self.last_agy_resumed_session_id = Some(sid.clone());
                self.emit_acp_reclaim_report(
                    harness,
                    Some(local_tid),
                    ReclaimPhase::Idle,
                    Vec::new(),
                    format!("已通过 session/load 冷续 {harness_label} 原会话 {sid}（耗时 {latency_ms} ms）"),
                    false,
                );
            }

            // Process preserved control/metadata/interaction events that arrived during `session/load`
            // (and any post-load events already queued) in exact arrival order now that the client
            // and session state are registered.
            for ev in deferred_events {
                self.handle_agy_event(local_tid.to_string(), ev);
            }

            self.sample_and_emit_memory();
            None
        };
        Ok(AgyEnsureOutcome {
            session_id: sid,
            cold_resumed: is_cold_resume,
            reset_for_model_family,
            spawned_new_client: true,
            needs_reset_to_default_for_skip,
            deferred_commit,
        })
    }

    /// Returns `true` when the live ACP client and `agy_session_ids` for `local_tid` still point
    /// to `commit.session_id` (`P1-R5-03`, `P1-R6-04`), ensuring a closed/superseded session is
    /// never bound to SQLite.
    pub(super) fn deferred_agy_ensure_is_live(
        &self,
        local_tid: &str,
        commit: &DeferredAgyEnsureCommit,
    ) -> bool {
        self.agy_clients.contains_key(local_tid)
            && self
                .agy_session_ids
                .get(local_tid)
                .is_some_and(|live_sid| live_sid == &commit.session_id)
    }

    /// Finalizes post-commit in-memory state, journals, catalog/mode events, and background
    /// observers for a deferred ACP ensure AFTER the single atomic SQLite `IMMEDIATE` transaction
    /// (`commit_thread_config_atomically`) has already committed (`P1-R4-01..03`, `P1-R5-02/03`,
    /// `P1-R6-04`).
    pub(super) fn finalize_committed_deferred_agy_ensure(
        &mut self,
        local_tid: &str,
        commit: DeferredAgyEnsureCommit,
        config_db_updated: bool,
        now: i64,
    ) -> Vec<AgyEvent> {
        if let Some(reset) = commit.deferred_model_family_reset {
            self.agy_pending_mode_restore.remove(local_tid);
            self.emit(CoreEvent::NativeSessionUpdated {
                thread_id: local_tid.to_string(),
                native_session_id: None,
            });
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.session.model_family_reset",
                &serde_json::json!({
                    "previous_native_session_id": reset.previous_native_sid,
                    "previous_model": reset.previous_model,
                    "next_model": reset.next_model,
                    "previous_family": reset.previous_family.code(),
                    "next_family": reset.next_family.code(),
                })
                .to_string(),
                now,
            );
        }

        if let Some(restart) = commit.deferred_permission_restart {
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.session.permission_restart",
                &serde_json::json!({
                    "native_session_id": restart.native_session_id,
                    "previous_skip_permissions": restart.previous_skip_permissions,
                    "require_skip_permissions": restart.require_skip_permissions,
                })
                .to_string(),
                now,
            );
        }

        let _ = self.db.append_journal_event(
            Some(local_tid),
            "agy.session.bound",
            &serde_json::json!({
                "native_session_id": commit.session_id,
                "cold_resumed": commit.cold_resumed,
                "resume_latency_ms": commit.resume_latency_ms,
            })
            .to_string(),
            now,
        );
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: local_tid.to_string(),
            native_session_id: Some(commit.session_id.clone()),
        });

        let (current_model, current_thinking) = self.emit_acp_catalog(
            commit.harness,
            &commit.config_options,
            &commit.available_models,
            commit.current_model_id.as_deref(),
        );
        if commit.saved_config_was_empty && !config_db_updated {
            self.sync_agy_thread_config_from_options(
                local_tid,
                current_model,
                current_thinking,
                now,
            );
        }
        if commit.is_agy_native && !commit.available_modes.is_empty() {
            self.emit(CoreEvent::AgyModesLoaded {
                modes: commit.available_modes,
            });
        }
        if commit.is_agy_native {
            self.init_agy_background(local_tid, &commit.session_id, commit.cold_resumed);
        }
        if let Some(latency_ms) = commit.resume_latency_ms {
            let harness_label = commit.harness.label();
            self.last_agy_resume_latency_ms = Some(latency_ms);
            self.last_agy_resumed_session_id = Some(commit.session_id.clone());
            self.emit_acp_reclaim_report(
                commit.harness,
                Some(local_tid),
                ReclaimPhase::Idle,
                Vec::new(),
                format!(
                    "已通过 session/load 冷续 {harness_label} 原会话 {}（耗时 {latency_ms} ms）",
                    commit.session_id
                ),
                false,
            );
        }

        commit.deferred_events
    }

    pub(super) fn init_agy_background(&mut self, local_tid: &str, sid: &str, cold: bool) {
        let tracker = self
            .agy_background_trackers
            .entry(local_tid.to_string())
            .or_default();
        let mut observer = AgyWakeObserver::new();
        if cold {
            observer.seed_baseline(self.agy_native_reader.as_ref(), sid, tracker);
            // A kill or an empty list need not produce a native SYSTEM_MESSAGE.
            // Reuse the durable journal, scoped to this thread and native session.
            if let Ok(mut stmt) = self.db.conn().prepare(
                "SELECT payload_json FROM event_journal WHERE thread_id = ?1 AND event_type IN (
                    'agy.background_task.settled', 'agy.background_task.killed',
                    'agy.background_task.reconciled_empty_list', 'agy.background_task.reconciled_idle')",
            ) && let Ok(rows) = stmt.query_map([local_tid], |row| row.get::<_, String>(0))
            {
                let prefix = format!("{sid}/task-");
                for payload in rows.flatten() {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload)
                        && let Some(id) = value["task_id"].as_str()
                        && id.starts_with(&prefix)
                    {
                        tracker.settle_task(id);
                    }
                }
            }
        } else {
            observer.set_last_native_status(self.agy_native_reader.read_conversation_status(sid));
            observer.advance_wake_baseline(self.agy_native_reader.as_ref(), sid);
        }
        self.agy_wake_observers
            .insert(local_tid.to_string(), observer);
        self.emit_agy_background_status(local_tid, None);
    }

    /// Advances the thread's `AgyWakeObserver` wake-reply step watermark past the current
    /// `transcript.jsonl` tail (`WO-201`) so previously-streamed foreground ACP turns can never
    /// be retroactively harvested as autonomous wake replies.
    pub(super) fn advance_agy_wake_baseline(&mut self, local_tid: &str) {
        let Some(sid) = self.agy_session_ids.get(local_tid).cloned() else {
            return;
        };
        let observer = self
            .agy_wake_observers
            .entry(local_tid.to_string())
            .or_default();
        observer.advance_wake_baseline(self.agy_native_reader.as_ref(), &sid);
    }

    pub(super) fn apply_agy_config_overrides(
        &mut self,
        local_tid: &str,
        sid: &str,
        desired_model: Option<&str>,
        desired_thinking: Option<ThinkingLevel>,
    ) -> Result<AgyConfigOverrideOutcome, HarnessError> {
        let mut drained_events = Vec::new();
        match self.apply_agy_config_overrides_with_options(
            local_tid,
            sid,
            desired_model,
            desired_thinking,
            AgyConfigOverrideOptions::default(),
            &mut drained_events,
        ) {
            Ok(mut outcome) => {
                outcome.drained_events = drained_events;
                Ok(outcome)
            }
            Err(err) => {
                if self.agy_clients.contains_key(local_tid) {
                    for ev in drained_events {
                        self.handle_agy_event(local_tid.to_string(), ev);
                    }
                }
                Err(err)
            }
        }
    }

    pub(super) fn apply_agy_config_overrides_with_options(
        &mut self,
        local_tid: &str,
        sid: &str,
        desired_model: Option<&str>,
        desired_thinking: Option<ThinkingLevel>,
        options: AgyConfigOverrideOptions,
        drained_events_out: &mut Vec<AgyEvent>,
    ) -> Result<AgyConfigOverrideOutcome, HarnessError> {
        let harness = self.acp_harness_for_thread(local_tid, unix_epoch_ms());
        let is_agy_native = harness.is_agy_native();
        let harness_label = harness.label();
        let mut suppress_guard: Option<AgyConfigUpdateSuppressionGuard> = None;
        let prev_mode = self.agy_current_modes.get(local_tid).cloned();
        let prev_opts = self.agy_config_options.get(local_tid).cloned();
        let prev_avail = self.agy_available_models.get(local_tid).cloned();
        let prev_reported_model = self
            .agy_clients
            .get(local_tid)
            .and_then(AgyClient::acp_reported_model);
        let prev_reported_mode = self
            .agy_clients
            .get(local_tid)
            .and_then(AgyClient::acp_reported_mode);
        let prev_opened_family = self
            .agy_clients
            .get(local_tid)
            .and_then(AgyClient::opened_model_family);
        let mut outcome = AgyConfigOverrideOutcome::default();
        let mut live_config_rpc_count = 0usize;
        let client_pending_recycle = self.agy_pending_recycle_threads.contains_key(local_tid);
        let mut activate_config_suppression = |client: &AgyClient| {
            if suppress_guard.is_none() {
                suppress_guard = Some(client.suppress_config_option_updates());
                drained_events_out.extend(client.drain_queued_events_excluding_config_updates());
            }
        };

        let apply_res: Result<(), HarnessError> = (|| {
            if let Some(mid) = desired_model {
                let trimmed_mid = mid.trim();
                if !trimmed_mid.is_empty() {
                    let current_opts = self
                        .agy_config_options
                        .get(local_tid)
                        .cloned()
                        .unwrap_or_default();
                    let model_opt = current_opts
                        .iter()
                        .find(|o| o.category.as_deref() == Some("model") || o.id == "model");
                    let available: Vec<&str> = model_opt
                        .map(|o| o.options.iter().map(|c| c.value.as_str()).collect())
                        .unwrap_or_default();
                    if !available.is_empty() {
                        let Some((cfg_id, target_val)) =
                            resolve_agy_model_config_target(&current_opts, trimmed_mid)
                        else {
                            return Err(HarnessError::new(format!(
                                "agy 当前会话不支持模型 '{trimmed_mid}'（可用列表：[{}]）",
                                available.join(", ")
                            )));
                        };
                        let prev_val = current_opts
                            .iter()
                            .find(|o| o.id == cfg_id)
                            .map(|o| o.current_value.trim().to_string())
                            .filter(|s| !s.is_empty());
                        let already_selected = !client_pending_recycle
                            && prev_val.as_deref() == Some(target_val.as_str());
                        if already_selected {
                            if let Some(client) = self.agy_clients.get(local_tid) {
                                client.set_acp_reported_model(Some(&target_val));
                                if is_agy_native {
                                    client.set_opened_model_family(agy_model_family_for_model(
                                        Some(&target_val),
                                    ));
                                }
                            }
                            outcome.updated_current_model = Some(target_val);
                        } else {
                            let Some(client) = self.agy_clients.get(local_tid) else {
                                return Err(HarnessError::new(
                                    "agy ACP 会话进程未就绪，无法切换模型",
                                ));
                            };
                            activate_config_suppression(client);
                            live_config_rpc_count += 1;
                            let updated =
                                client.session_set_config_option(sid, &cfg_id, &target_val)?;
                            let returned_model = updated
                                .iter()
                                .find(|o| {
                                    o.id == cfg_id
                                        || o.category.as_deref() == Some("model")
                                        || o.id == "model"
                                })
                                .map(|o| o.current_value.trim())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            if let Some(ref actual) = returned_model {
                                if actual != &target_val && actual != trimmed_mid {
                                    return Err(HarnessError::new(format!(
                                        "{harness_label} ACP 未切换到目标模型 '{target_val}'（实际当前模型：'{actual}'）"
                                    )));
                                }
                            } else if options.require_confirmed_model_switch {
                                return Err(HarnessError::new(format!(
                                    "{harness_label} ACP 未确认将模型切换到 '{target_val}'"
                                )));
                            }
                            let confirmed_model =
                                returned_model.unwrap_or_else(|| target_val.clone());
                            if let Some(client) = self.agy_clients.get(local_tid) {
                                client.set_acp_reported_model(Some(&confirmed_model));
                                if is_agy_native {
                                    client.set_opened_model_family(agy_model_family_for_model(
                                        Some(&confirmed_model),
                                    ));
                                }
                            }
                            if !updated.is_empty() {
                                self.agy_config_options
                                    .insert(local_tid.to_string(), updated.clone());
                                outcome.updated_config_options = Some(updated);
                            }
                            outcome.updated_current_model = Some(confirmed_model);
                        }
                    } else {
                        // P1-R5-01 / P1-R14-02: When ACP omitted model choices in `configOptions`,
                        // check whether the caller explicitly required confirmed switching OR ACP
                        // explicitly reported a `current_model` conflicting with `trimmed_mid`.
                        // Preserve complete empty-catalog compatibility ONLY when ACP reported
                        // neither `currentModelId` nor `configOptions`.
                        let reported_current = self.live_agy_current_model(local_tid);
                        let explicit_model_conflict = reported_current
                            .as_deref()
                            .is_some_and(|actual| actual != trimmed_mid);
                        if options.require_confirmed_model_switch || explicit_model_conflict {
                            let cfg_id = model_opt
                                .map(|o| o.id.clone())
                                .unwrap_or_else(|| "model".to_string());
                            if !client_pending_recycle
                                && reported_current.as_deref() == Some(trimmed_mid)
                            {
                                if let Some(client) = self.agy_clients.get(local_tid) {
                                    client.set_acp_reported_model(Some(trimmed_mid));
                                    if is_agy_native {
                                        client.set_opened_model_family(
                                            agy_model_family_for_model(Some(trimmed_mid)),
                                        );
                                    }
                                }
                                outcome.updated_current_model = Some(trimmed_mid.to_string());
                            } else if !(reported_current.is_none()
                                && options.allow_cold_resume_empty_catalog
                                && model_opt.is_none())
                            {
                                let Some(client) = self.agy_clients.get(local_tid) else {
                                    return Err(HarnessError::new(
                                        "agy ACP 会话进程未就绪，无法切换模型",
                                    ));
                                };
                                activate_config_suppression(client);
                                live_config_rpc_count += 1;
                                let updated =
                                    client.session_set_config_option(sid, &cfg_id, trimmed_mid)?;
                                let returned_model = updated
                                    .iter()
                                    .find(|o| {
                                        o.id == cfg_id
                                            || o.category.as_deref() == Some("model")
                                            || o.id == "model"
                                    })
                                    .map(|o| o.current_value.trim())
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string);
                                let Some(confirmed_model) =
                                    returned_model.filter(|actual| actual == trimmed_mid)
                                else {
                                    return Err(HarnessError::new(format!(
                                        "{harness_label} ACP 无法将当前模型（{}）切换到目标模型 '{trimmed_mid}'",
                                        reported_current.as_deref().unwrap_or("unknown")
                                    )));
                                };
                                if let Some(client) = self.agy_clients.get(local_tid) {
                                    client.set_acp_reported_model(Some(&confirmed_model));
                                    if is_agy_native {
                                        client.set_opened_model_family(
                                            agy_model_family_for_model(Some(&confirmed_model)),
                                        );
                                    }
                                }
                                if !updated.is_empty() {
                                    self.agy_config_options
                                        .insert(local_tid.to_string(), updated.clone());
                                    outcome.updated_config_options = Some(updated);
                                }
                                outcome.updated_current_model = Some(confirmed_model);
                            }
                        }
                    }
                }
            }
            if let Some(level) = desired_thinking {
                let current_opts = self
                    .agy_config_options
                    .get(local_tid)
                    .cloned()
                    .unwrap_or_default();
                let available: Vec<&str> = current_opts
                    .iter()
                    .find(|o| {
                        o.id == "thought_level" || o.category.as_deref() == Some("thought_level")
                    })
                    .map(|o| o.options.iter().map(|c| c.value.as_str()).collect())
                    .unwrap_or_default();
                // Skip preflight when ACP has not reported `thought_level` options (e.g. cold resume).
                if !available.is_empty() {
                    let Some((cfg_id, target_val)) =
                        resolve_agy_thought_level_target(&current_opts, level)
                    else {
                        return Err(HarnessError::new(format!(
                            "agy 当前会话不支持思考档位 '{}'（可用列表：[{}]）",
                            level.code(),
                            available.join(", ")
                        )));
                    };
                    let prev_thinking_val = current_opts
                        .iter()
                        .find(|o| o.id == cfg_id)
                        .map(|o| o.current_value.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let already_selected = !client_pending_recycle
                        && prev_thinking_val
                            .as_deref()
                            .is_some_and(|v| v.eq_ignore_ascii_case(&target_val));
                    if !already_selected {
                        let Some(client) = self.agy_clients.get(local_tid) else {
                            return Err(HarnessError::new(
                                "agy ACP 会话进程未就绪，无法切换思考档位",
                            ));
                        };
                        activate_config_suppression(client);
                        live_config_rpc_count += 1;
                        let updated = client.session_set_config_option(sid, &cfg_id, &target_val)?;
                        // P1-R6-01 (Path B): Re-verify after thinking_level `session/set_config_option`
                        // returns full `configOptions` that the final reported current model STILL
                        // equals the requested target model; treat any drift as switch failure.
                        if let Some(req_model) = desired_model
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            && (options.require_confirmed_model_switch
                                || outcome.updated_current_model.is_some())
                        {
                            let expected_model = outcome
                                .updated_current_model
                                .as_deref()
                                .unwrap_or(req_model);
                            let post_model_opt = updated.iter().find(|o| {
                                o.category.as_deref() == Some("model") || o.id == "model"
                            });
                            let post_reported_model = post_model_opt
                                .map(|o| o.current_value.trim())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .or_else(|| {
                                    self.agy_clients
                                        .get(local_tid)
                                        .and_then(AgyClient::acp_reported_model)
                                });
                            let model_cleared = post_model_opt
                                .is_some_and(|o| o.current_value.trim().is_empty());
                            let model_drifted = post_reported_model.as_deref().is_some_and(
                                |actual| actual != expected_model && actual != req_model,
                            );
                            let model_unconfirmed = options.require_confirmed_model_switch
                                && outcome.updated_current_model.is_some()
                                && post_reported_model.is_none();
                            if model_cleared || model_drifted || model_unconfirmed {
                                return Err(HarnessError::new(format!(
                                    "{harness_label} ACP 切换思考档位后实际当前模型（{}）与目标模型 '{expected_model}' 不一致",
                                    post_reported_model.as_deref().unwrap_or("unknown")
                                )));
                            }
                        }
                        if !updated.is_empty() {
                            self.agy_config_options
                                .insert(local_tid.to_string(), updated.clone());
                            outcome.updated_config_options = Some(updated);
                        }
                    }
                }
            }
            Ok(())
        })();

        let sent_live_mutation_rpc = live_config_rpc_count > 0;
        outcome.live_config_rpc_count = live_config_rpc_count;
        outcome.sent_live_mutation_rpc = sent_live_mutation_rpc;
        outcome.sent_multi_step_config_rpcs = live_config_rpc_count >= 2;
        if let Err(err) = apply_res {
            // P1-R7-03 / P1-R7-04 / P1-R12-02 / P1-R13-03: Whenever a live mutating RPC was
            // dispatched to a reused ACP client and ANY subsequent confirmation/override step fails:
            // - If active background activity OR unconsumed queued ACP events exist on a reused
            //   client (`!is_fresh_spawned_client`), NEVER tear down the client or clear its
            //   background trackers / wake observers — mark the thread in
            //   `agy_pending_recycle_threads` and restore the pre-call memory snapshot.
            // - Otherwise tear down the client directly instead of issuing compensating RPCs.
            if options.teardown_on_live_rpc_failure && sent_live_mutation_rpc {
                if !options.is_fresh_spawned_client
                    && self.agy_clients.contains_key(local_tid)
                    && (self.has_active_agy_background_activity(local_tid, unix_epoch_ms())
                        || self.has_queued_agy_events(local_tid)
                        || !drained_events_out.is_empty())
                {
                    self.mark_agy_pending_recycle(local_tid, false);
                } else {
                    self.shutdown_agy_client_for_permission_restart(local_tid);
                }
            } else if sent_live_mutation_rpc && self.agy_clients.contains_key(local_tid) {
                self.mark_agy_pending_recycle(local_tid, false);
            }
            self.restore_agy_memory_snapshot(
                local_tid,
                prev_mode,
                prev_opts,
                prev_avail,
                prev_reported_model.as_deref(),
                prev_reported_mode.as_deref(),
                prev_opened_family,
            );
            return Err(err);
        }

        // P1-R5-02: Only emit catalog once AFTER both model & thinking succeed, and suppress
        // completely when `defer_catalog_emit` is set (caller merges into deferred commit / emits
        // once after all persistence succeeds).
        if !options.defer_catalog_emit
            && let Some(ref latest_opts) = outcome.updated_config_options
        {
            let avail = self
                .agy_available_models
                .get(local_tid)
                .cloned()
                .unwrap_or_default();
            let _ = self.emit_acp_catalog(
                harness,
                latest_opts,
                &avail,
                outcome.updated_current_model.as_deref(),
            );
        }
        outcome.config_update_suppress_guard = suppress_guard;
        Ok(outcome)
    }

    /// Restores the pre-request in-memory ACP mode, catalog, and client metadata snapshot
    /// (`P1-R7-03`, `P1-R7-04`, `P2-R7-01`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn restore_agy_memory_snapshot(
        &mut self,
        local_tid: &str,
        prev_current_mode: Option<String>,
        prev_config_options: Option<Vec<AgyConfigOption>>,
        prev_available_models: Option<Vec<AgyAvailableModel>>,
        prev_reported_model: Option<&str>,
        prev_reported_mode: Option<&str>,
        prev_opened_family: Option<AgyModelFamily>,
    ) {
        match prev_current_mode {
            Some(mode) => {
                self.agy_current_modes.insert(local_tid.to_string(), mode);
            }
            None => {
                self.agy_current_modes.remove(local_tid);
            }
        }
        match prev_config_options {
            Some(opts) => {
                self.agy_config_options.insert(local_tid.to_string(), opts);
            }
            None => {
                self.agy_config_options.remove(local_tid);
            }
        }
        match prev_available_models {
            Some(avail) => {
                self.agy_available_models
                    .insert(local_tid.to_string(), avail);
            }
            None => {
                self.agy_available_models.remove(local_tid);
            }
        }
        if let Some(client) = self.agy_clients.get(local_tid) {
            client.set_acp_reported_model(prev_reported_model);
            client.set_acp_reported_mode(prev_reported_mode);
            client.restore_opened_model_family(prev_opened_family);
        }
    }

    fn sync_agy_client_reported_fields_from_config(
        &self,
        local_tid: &str,
        is_agy_native: bool,
        config_options: &[AgyConfigOption],
    ) {
        if let Some(mode_opt) = config_options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("mode") || opt.id == "mode")
            && !mode_opt.current_value.trim().is_empty()
            && let Some(client) = self.agy_clients.get(local_tid)
        {
            client.set_acp_reported_mode(Some(&mode_opt.current_value));
        }
        if let Some(model_opt) = config_options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("model") || opt.id == "model")
            && !model_opt.current_value.trim().is_empty()
            && let Some(client) = self.agy_clients.get(local_tid)
        {
            client.set_acp_reported_model(Some(&model_opt.current_value));
            if is_agy_native {
                client.set_opened_model_family(agy_model_family_for_model(Some(
                    &model_opt.current_value,
                )));
            }
        }
    }

    /// Handles asynchronous ACP `session/update(config_option_update)` notifications (`P1-R7-01`,
    /// `P1-R7-02`, `P1-R9`):
    /// - Trailing identical payloads are idempotent no-ops.
    /// - Any differing payload (including genuine external reverts to historical values) applies
    ///   immediately with zero write-side probing and zero time-window heuristics.
    pub(super) fn handle_agy_config_update(
        &mut self,
        local_tid: &str,
        harness: HarnessKind,
        is_agy_native: bool,
        config_options: Vec<AgyConfigOption>,
        now: i64,
    ) {
        // P1-R12-01 / P1-R12-02 / P1-R12-03: Ignore asynchronous `ConfigUpdate` notifications
        // emitted by a dirty/pending-recycle ACP client kept alive for background activity so
        // rejected or stale configs never overwrite SQLite or publish a dirty catalog.
        if self.agy_pending_recycle_threads.contains_key(local_tid) {
            return;
        }
        self.sync_agy_client_reported_fields_from_config(
            local_tid,
            is_agy_native,
            &config_options,
        );
        if self.agy_config_options.get(local_tid) == Some(&config_options) {
            return;
        }
        let avail = self
            .agy_available_models
            .get(local_tid)
            .cloned()
            .unwrap_or_default();
        self.agy_config_options
            .insert(local_tid.to_string(), config_options.clone());
        let (current_model, current_thinking) =
            self.emit_acp_catalog(harness, &config_options, &avail, None);
        self.sync_agy_thread_config_from_options(
            local_tid,
            current_model,
            current_thinking,
            now,
        );
    }

    pub(super) fn is_compact_slash_prompt(content: &str) -> bool {
        content
            .split_whitespace()
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case("/compact"))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_agy_prompt(
        &mut self,
        thread: &ThreadSummary,
        content: &str,
        images: Vec<ImageAttachment>,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        submitted_at: Instant,
        prediction: Option<PredictionRequest>,
    ) {
        let _ = self.dispatch_agy_prompt_with_policy(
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
    pub(super) fn dispatch_agy_prompt_with_policy(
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
        let prediction = prediction.filter(|req| self.prediction_is_current(&thread.id, req));
        if self.acp_factory_for(thread.harness).is_none() {
            return (
                false,
                Some(format!("{} 客户端工厂未配置", thread.harness.label())),
            );
        }
        let is_agy_native = thread.harness.is_agy_native();
        let harness_label = thread.harness.label();
        let now = unix_epoch_ms();
        if content.trim().is_empty() && images.is_empty() {
            let reason = format!("{harness_label} prompt 不能为空（既无正文也无图片附件）");
            self.emit(CoreEvent::Error {
                operation: "AgySubmitPrompt".into(),
                message: reason.clone(),
            });
            return (false, Some(reason));
        }
        if steer_policy == PromptSteerPolicy::ForbidSteer
            && self.active_agy_turns.contains_key(&thread.id)
        {
            return (false, None);
        }
        self.touch_agy_activity(&thread.id);
        if self.active_agy_turns.contains_key(&thread.id) {
            if is_agy_native {
                if let Some(observer) = self.agy_wake_observers.get_mut(&thread.id) {
                    observer.cancel_expected_wake();
                }
                self.advance_agy_wake_baseline(&thread.id);
            }
            // Reclaim replay can bypass the pre-submit flush. Detach the old
            // filter before deciding whether another ACP request can start.
            self.flush_agy_thought_block(&thread.id, now);
            self.flush_agy_text_block(&thread.id, now);
            if let Some(queue) = self
                .active_agy_turns
                .get_mut(&thread.id)
                .and_then(ActiveAgyTurn::deferred_steer_queue)
            {
                let pending_remote_reply = if steer_policy == PromptSteerPolicy::RequireSteer {
                    if let Some(reply) = pending_steer_reply.take() {
                        if reply.is_caller_gone() {
                            reply.disarm();
                            return (false, None);
                        }
                        Some(reply)
                    } else {
                        None
                    }
                } else {
                    None
                };
                queue.push(QueuedAgyPrompt {
                    thread: thread.clone(),
                    content: content.to_owned(),
                    images,
                    model_id,
                    thinking_level,
                    submitted_at,
                    prediction: None,
                    steer_policy,
                    pending_remote_reply,
                });
                return (true, None);
            }
        }

        // Mid-turn concurrent steering (`M3-01`): ACP supports issuing another `session/prompt`
        // while an earlier prompt is still active on the same session.
        // WO-160: Never inject per-turn `[WORKTREE POLICY FORBID]` prefixes or steering envelopes.
        let effective_content = content.to_string();
        if self.active_agy_turns.contains_key(&thread.id)
            && let (Some(client), Some(sid)) = (
                self.agy_clients.get(&thread.id),
                self.agy_session_ids.get(&thread.id).cloned(),
            )
        {
            let agy_images_res: Result<Vec<AgyImageBlock>, HarnessError> = if images.is_empty() {
                Ok(Vec::new())
            } else {
                let effective_model = model_id.clone().or_else(|| thread.model_id.clone());
                let prompt_cap = self
                    .agy_prompt_image_support
                    .get(&thread.id)
                    .copied()
                    .flatten();
                let cfg_opts = self
                    .agy_config_options
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let avail = self
                    .agy_available_models
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                validate_agy_supports_images(
                    prompt_cap,
                    cfg_opts,
                    avail,
                    effective_model.as_deref(),
                )
                .and_then(|()| encode_validated_images_base64(self.db.attachments_dir(), &images))
                .map(|pairs| {
                    pairs
                        .into_iter()
                        .map(|(mime_type, data_base64)| AgyImageBlock {
                            mime_type,
                            data_base64,
                        })
                        .collect()
                })
            };
            let agy_images = match agy_images_res {
                Ok(imgs) => imgs,
                Err(err) => {
                    let err_msg = clean_diagnostic(&err.message);
                    self.persist_and_emit_notice(
                        &thread.id,
                        "agy-err",
                        format!("agy 图像引导被拒绝：{err_msg}"),
                        now,
                    );
                    self.emit(CoreEvent::Error {
                        operation: "AgySteer".into(),
                        message: err_msg.clone(),
                    });
                    return (false, Some(err_msg));
                }
            };
            if steer_policy == PromptSteerPolicy::RequireSteer
                && let Some(reply) = pending_steer_reply.as_ref()
            {
                let caller_gone = reply.is_caller_gone();
                let expired = !caller_gone && reply.is_expired();
                if caller_gone {
                    if let Some(reply) = pending_steer_reply.take() {
                        reply.disarm();
                    }
                    return (false, None);
                }
                if expired {
                    if let Some(reply) = pending_steer_reply.take() {
                        reply.reply_steer_failed("ACP 插话等待超时，未派发");
                    }
                    return (false, None);
                }
            }
            let steer_result = match client.session_prompt_with_images_async(
                &sid,
                &effective_content,
                &agy_images,
            ) {
                Ok(req_id) => {
                    self.touch_agy_activity(&thread.id);
                    self.record_child_turn_activity(&thread.id);
                    if let Some(turn) = self.active_agy_turns.get_mut(&thread.id) {
                        turn.in_flight_prompt_ids.insert(req_id);
                        turn.last_persisted_text_item_id = None;
                        if Self::is_compact_slash_prompt(content) {
                            turn.prompt_is_compact = true;
                        }
                    }
                    if steer_policy == PromptSteerPolicy::RequireSteer
                        && let Some(reply) = pending_steer_reply.take()
                    {
                        if reply.is_caller_gone() {
                            reply.disarm();
                        } else {
                            self.pending_remote_acp_steer_replies
                                .insert((thread.id.clone(), req_id), reply);
                        }
                    }
                    if let Some(rec) = self.context_runtime.in_flight_receipts.get_mut(&thread.id) {
                        rec.agy_concurrent_steer_seen = true;
                    }
                    let _ = self.db.append_journal_event(
                        Some(&thread.id),
                        "agy.turn.steered",
                        &serde_json::json!({
                            "session_id": sid,
                            "request_id": req_id,
                        })
                        .to_string(),
                        now,
                    );
                    self.update_agy_running_action_summary(
                        &thread.id,
                        "已向 agy 运行中回合注入并发引导…".to_string(),
                        now,
                    );
                    (true, None)
                }
                Err(err) => {
                    let err_msg = clean_diagnostic(&err.message);
                    self.emit(CoreEvent::Error {
                        operation: "AgySteer".into(),
                        message: err_msg.clone(),
                    });
                    (false, Some(err_msg))
                }
            };
            return steer_result;
        }
        if steer_policy == PromptSteerPolicy::RequireSteer {
            return (
                false,
                Some(format!("当前 {harness_label} 会话没有可插话的运行中回合")),
            );
        }

        let setup_res: Result<(String, i64, String, Option<String>), (HarnessError, bool)> = (|| {
            // P1-R12-01(b) / P1-R12-03(Path A): If a previous background-keepalive event left
            // this thread marked pending recycle and background activity is now idle, recycle the
            // dirty/stale client first so `ensure_agy_client_for_thread` cleanly cold-resumes (or
            // resets cross-family) for the committed SQLite config.
            let had_pending_recycle = self.agy_pending_recycle_threads.contains_key(&thread.id);
            if had_pending_recycle {
                self.try_recycle_pending_agy_client_if_idle(&thread.id, now);
            }
            let pre_meta = self
                .db
                .get_thread_metadata(&thread.id, now)
                .ok()
                .flatten();
            let desired_model = model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| pre_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| thread.model_id.clone());
            let AgyEnsureOutcome {
                session_id: mut sid,
                cold_resumed: first_cold_resumed,
                reset_for_model_family,
                spawned_new_client: _,
                needs_reset_to_default_for_skip: _,
                deferred_commit: _,
            } = self
                .ensure_agy_client_for_thread(
                    &thread.id,
                    &thread.workspace_id,
                    desired_model.as_deref(),
                    Some(submitted_at),
                    now,
                )
                .map_err(|err| (err, false))?;

            // P1-R12-01(c) / P1-R12-03(Path A): If the dirty/deferred-config client could NOT be
            // recycled because background activity is still running, never silently reuse cached
            // `already_selected` or send unisolatable live config mutations — reject cleanly until
            // background work finishes (cross-family switches are already caught inside
            // `ensure_agy_client_for_thread` above).
            if self.agy_pending_recycle_threads.contains_key(&thread.id)
                && self.agy_clients.contains_key(&thread.id)
            {
                return Err((
                    HarnessError::new(format!(
                        "{harness_label} 当前会话存在待回收的配置变更且仍有后台任务运行中，暂不能在未回收的会话上发送新消息，请等待后台任务结束后重试"
                    )),
                    false,
                ));
            }

            let refreshed_meta = self
                .db
                .get_thread_metadata(&thread.id, now)
                .ok()
                .flatten();
            let effective_model = model_id
                .clone()
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.model_id.clone()))
                .or_else(|| thread.model_id.clone());
            let effective_thinking = thinking_level
                .or_else(|| refreshed_meta.as_ref().and_then(|m| m.thinking_level))
                .or(thread.thinking_level);

            if self.has_active_agy_background_activity(&thread.id, now)
                && self.would_send_multi_step_agy_config_rpcs(
                    &thread.id,
                    effective_model.as_deref(),
                    effective_thinking,
                    false,
                    false,
                )
            {
                return Err((
                    HarnessError::new(format!(
                        "{harness_label} 当前会话仍有后台任务运行中，暂不能在发送前执行多步模型与思考档位切换，请等待后台任务结束后重试"
                    )),
                    false,
                ));
            }

            let mut override_outcome = self
                .apply_agy_config_overrides(
                    &thread.id,
                    &sid,
                    effective_model.as_deref(),
                    effective_thinking,
                )
                .map_err(|err| (err, false))?;
            for ev in std::mem::take(&mut override_outcome.drained_events) {
                self.handle_agy_event(thread.id.clone(), ev);
            }

            // P1-R12-01(b) / P1-R12-03(Path A) / P1-R13-01 / P1-R13-02(Path A): When aligning a
            // cold-resumed / pending-recycle session with SQLite dispatched multi-step `model` +
            // `thought_level` RPCs, recycle the idle process BEFORE `session/prompt` and
            // cold-resume a clean process so delayed step-1 intermediate `config_option_update`
            // notifications can never regress SQLite.
            if override_outcome.sent_multi_step_config_rpcs
                && (first_cold_resumed || had_pending_recycle)
            {
                if !self.has_active_agy_background_activity(&thread.id, now)
                    && self.recycle_idle_agy_client_preserving_committed_config(
                        &thread.id, false, now,
                    )
                {
                    let re_ensured = self
                        .ensure_agy_client_for_thread_verifying_config(
                            &thread.id,
                            &thread.workspace_id,
                            effective_model.as_deref(),
                            effective_thinking,
                            Some(submitted_at),
                            now,
                        )
                        .map_err(|err| {
                            self.sample_and_emit_memory();
                            (err, false)
                        })?;
                    sid = re_ensured.session_id;
                    self.sample_and_emit_memory();
                } else {
                    // P1-R13-02 (Path A): If recycling after pre-send multi-step config adjustment
                    // fails, mark pending recycle when the client is still alive and abort BEFORE
                    // cancelling expected wakes or calling `session/prompt`.
                    if self.agy_clients.contains_key(&thread.id) {
                        self.mark_agy_pending_recycle(&thread.id, false);
                    }
                    return Err((
                        HarnessError::new(format!(
                            "{harness_label} 发送前多步配置调整后的会话暂无法安全回收，已中止发送，请等待后台任务或待处理交互结束后重试"
                        )),
                        false,
                    ));
                }
            }
            drop(override_outcome.config_update_suppress_guard.take());

            if !first_cold_resumed {
                let _ = self.db.bind_thread_frozen_prefix(
                    &thread.id,
                    None,
                    Some(&sid),
                    Some(crate::store::AgyBillingProvenance::DefaultAgentClean),
                    now,
                );
            } else {
                let _ = self
                    .db
                    .bind_thread_frozen_prefix(&thread.id, None, Some(&sid), None, now);
            }

            // WO-160: Probe read-only Agy compaction step watermark before ordinary turns (agy only);
            // if unreadable when native_home is configured, mark `OpaqueConservative` honestly.
            let pre_step_for_compact = if is_agy_native {
                match crate::harness::agy_usage::probe_agy_max_compaction_step(
                    self.agy_native_home.as_deref(),
                    &sid,
                ) {
                    Ok(Some(step)) => {
                        let _ = self.db.record_agy_db_compaction_step(&thread.id, step, now);
                        Some(step)
                    }
                    Ok(None) => None,
                    Err(_) => {
                        if self.agy_native_home.is_some() {
                            let _ = self.db.set_thread_observability_mode(
                                &thread.id,
                                crate::store::ContextObservabilityMode::OpaqueConservative,
                                now,
                            );
                        }
                        None
                    }
                }
            } else {
                None
            };
            if is_agy_native && Self::is_compact_slash_prompt(content) {
                self.context_runtime
                    .pending_agy_manual_compact_windows
                    .insert(thread.id.clone(), (pre_step_for_compact, now));
            }

            if reset_for_model_family
                && refreshed_meta.as_ref().and_then(|m| m.model_id.as_deref())
                    != effective_model.as_deref()
                && self
                    .db
                    .update_thread_config(
                        &thread.id,
                        effective_model.as_deref(),
                        effective_thinking,
                        now,
                    )
                    .unwrap_or(false)
            {
                self.emit(CoreEvent::ThreadConfigUpdated {
                    thread_id: thread.id.clone(),
                    model_id: effective_model.clone(),
                    thinking_level: effective_thinking,
                });
            }

            // WO-160 (T-03): Final send-point envelope assembly (first-turn concise bootstrap
            // <= 260 B + dynamic pinned facts / handoff / relay). Skips slash commands!
            let prepared_wire = self
                .prepare_final_wire_payload_and_stage_receipt(
                    thread,
                    &effective_content,
                    Some(&sid),
                    None,
                    now,
                )
                .map_err(|reason| (HarnessError::new(reason), false))?;
            let merged_images = merge_recovered_images(prepared_wire.recovered_images, images);

            let agy_images: Vec<AgyImageBlock> = if merged_images.is_empty() {
                Vec::new()
            } else {
                let prompt_cap = self
                    .agy_prompt_image_support
                    .get(&thread.id)
                    .copied()
                    .flatten();
                let cfg_opts = self
                    .agy_config_options
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let avail = self
                    .agy_available_models
                    .get(&thread.id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                validate_agy_supports_images(
                    prompt_cap,
                    cfg_opts,
                    avail,
                    effective_model.as_deref(),
                )
                .map_err(|err| (err, false))?;
                encode_validated_images_base64(self.db.attachments_dir(), &merged_images)
                    .map_err(|err| (err, false))?
                    .into_iter()
                    .map(|(mime_type, data_base64)| AgyImageBlock {
                        mime_type,
                        data_base64,
                    })
                    .collect()
            };

            // Strict write-before-wire barrier (`staged -> dispatched`) BEFORE `session/prompt` (`P1-01`).
            self.mark_receipt_dispatched_before_wire(
                &thread.id,
                prepared_wire.staged_receipt,
                Some(&sid),
                None,
                None,
                now,
            )
            .map_err(|reason| (HarnessError::new(reason), false))?;

            if is_agy_native {
                if let Some(observer) = self.agy_wake_observers.get_mut(&thread.id) {
                    observer.cancel_expected_wake();
                }
                self.advance_agy_wake_baseline(&thread.id);
                if let Some(tracker) = self.agy_background_trackers.get_mut(&thread.id) {
                    tracker.clear_pending_idle_confirm();
                }
            }
            let client = self
                .agy_clients
                .get(&thread.id)
                .ok_or_else(|| (HarnessError::new("agy ACP 会话进程未就绪"), false))?;
            let client_instance_id = client.client_instance_id().to_string();
            if let Some(wake) = self.in_flight_watch_wakes.get_mut(&thread.id) {
                wake.dispatch_attempted = true;
            }
            if let Some(wake) = self.in_flight_timer_wakes.get_mut(&thread.id) {
                wake.dispatch_attempted = true;
            }
            let executed_model_id = effective_model.clone().or_else(|| {
                self.db
                    .get_thread_metadata(&thread.id, now)
                    .ok()
                    .flatten()
                    .and_then(|m| m.model_id)
            });
            // WO-166: Never append legacy `[SB1:<nonce>]` suffix to new user turns.
            let req_id = client
                .session_prompt_with_images_async(
                    &sid,
                    &prepared_wire.wire_content,
                    &agy_images,
                )
                .map_err(|err| (err, true))?;
            Ok((sid, req_id, client_instance_id, executed_model_id))
        })();

        match setup_res {
            Ok((sid, req_id, client_instance_id, executed_model_id)) => {
                // WO-160 (P1-02): Local enqueue is NOT server-side ACP acceptance! Bind owning
                // `(client_instance_id, initial_request_id)` and wait for genuine ACP response /
                // unambiguous streaming evidence before confirming the receipt.
                self.bind_in_flight_agy_prompt_identity(&thread.id, &client_instance_id, req_id, now);
                let mut in_flight_prompt_ids = HashSet::new();
                in_flight_prompt_ids.insert(req_id);
                let metrics = TurnMetrics {
                    elapsed_secs: Some(0),
                    context_used_tokens: thread.turn_metrics.context_used_tokens,
                    context_window_tokens: thread.turn_metrics.context_window_tokens,
                };
                let initial_summary = format!("{harness_label} 正在思考与执行…");
                self.active_agy_turns.insert(
                    thread.id.clone(),
                    ActiveAgyTurn {
                        in_flight_prompt_ids,
                        executed_model_id,
                        started_at: Instant::now(),
                        first_output_at: None,
                        stream_meter: StreamGenerationMeter::new(),
                        last_elapsed_secs: 0,
                        last_action_summary: initial_summary.clone(),
                        turn_metrics: metrics.clone(),
                        active_text_item_id: None,
                        active_text_message_id: None,
                        last_persisted_text_item_id: None,
                        prediction: TurnPrediction::new(prediction),
                        unfinished_frames: Vec::new(),
                        deferred_steers: None,
                        active_thought_item_id: None,
                        in_flight_thought: FilteredText::default(),
                        tools_by_wire_id: HashMap::new(),
                        completed_tool_file: None,
                        confirmed_file_changes: Vec::new(),
                        prompt_is_compact: Self::is_compact_slash_prompt(content),
                        emitted_assistant_text: false,
                    },
                );
                self.record_child_turn_activity(&thread.id);
                let has_pending_interactions = self
                    .pending_agy_interactions
                    .values()
                    .any(|p| p.local_thread_id == thread.id);
                let running = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else {
                    ThreadRunState::Running {
                        action_summary: initial_summary,
                    }
                };
                let _ = self
                    .db
                    .update_thread_state_and_metrics(&thread.id, &running, &metrics, now);
                // WO-160 (P1-02): When a WO-160 staged receipt is in flight, defer delegation &
                // watch-wake acceptance until genuine ACP streaming/completion confirms the
                // initial `(client_instance_id, request_id)` so a pre-accept crash cleanly marks
                // `UnknownDispatch` instead of falsely `Accepted`.
                if !self
                    .context_runtime
                    .in_flight_receipts
                    .contains_key(&thread.id)
                {
                    let acceptance = NativeAcceptanceEvidence::Agy {
                        session_id: sid,
                        prompt_rpc_id: req_id,
                    };
                    self.complete_in_flight_watch_wake_delivered(&thread.id, &acceptance, now);
                    self.record_delegation_accepted_for_child(&thread.id, acceptance, now);
                }
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: running,
                    turn_metrics: metrics,
                });
            }
            Err((err, attempted)) => {
                let message = clean_diagnostic(&err.message);
                let is_unknown_acceptance =
                    attempted && is_unknown_acceptance_transport_error(&err);
                self.settle_in_flight_receipt_on_error(&thread.id, is_unknown_acceptance, now);
                self.clear_child_turn_activity(&thread.id);
                self.on_long_session_compaction_finished(&thread.id, false, now);
                let has_active_local_bg = !attempted
                    && is_agy_native
                    && (self
                        .agy_background_trackers
                        .get(&thread.id)
                        .is_some_and(AgyBackgroundTracker::has_active_work)
                        || self
                            .agy_wake_observers
                            .get(&thread.id)
                            .is_some_and(AgyWakeObserver::is_observing));
                let fallback_state = if has_active_local_bg {
                    let bg_status = self.emit_agy_background_status(&thread.id, None);
                    ThreadRunState::Running {
                        action_summary: bg_status.summary,
                    }
                } else {
                    ThreadRunState::Idle
                };
                let _ = self.db.update_thread_state_and_metrics(
                    &thread.id,
                    &fallback_state,
                    &thread.turn_metrics,
                    now,
                );
                let watch_failure_action = if is_unknown_acceptance {
                    self.mark_scheduled_run_unknown_acceptance(&thread.id);
                    self.fail_in_flight_watch_wake_undeliverable(&thread.id, &message, now);
                    WatchWakeFailureAction::NotAWatchWake
                } else {
                    self.revert_in_flight_watch_wake_to_pending(&thread.id, &message, now)
                };
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: thread.id.clone(),
                    state: fallback_state,
                    turn_metrics: thread.turn_metrics.clone(),
                });
                // WO-160 (R3-P1-03): Category 3 (unknown acceptance) MUST NOT falsely settle
                // child delegation or target watches as `Failed`, and MUST NOT invoke fallback!
                // Still settle any active scheduled task run via `settle_scheduled_task_run_for_thread`,
                // which honors `unknown_acceptance = true` by skipping all backup models (`R-223` P1-2).
                if is_unknown_acceptance {
                    self.record_delegation_unknown_dispatch_for_child(&thread.id, &message, now);
                    self.settle_scheduled_task_run_for_thread(
                        &thread.id,
                        WatchTerminalOutcome::Failed,
                        Some(&message),
                        now,
                    );
                    self.persist_and_emit_notice(
                        &thread.id,
                        "agy-unknown-acceptance",
                        format!("agy 派发后受理状态未知（{message}），已禁止自动重发与误结失败。"),
                        now,
                    );
                    return (false, None);
                }
                if !attempted
                    && (message.contains("超出")
                        || message.contains("已拦截")
                        || message.contains("已硬阻断")
                        || message.contains("已阻止"))
                {
                    self.suppress_scheduled_run_fallback_for_config_error(&thread.id);
                }
                if !has_active_local_bg {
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
                }
                if watch_failure_action == WatchWakeFailureAction::NotAWatchWake {
                    self.persist_and_emit_notice(
                        &thread.id,
                        "agy-err",
                        format!("agy 启动/派发失败：{}", message),
                        now,
                    );
                }
                self.emit(CoreEvent::Error {
                    operation: "AgySubmitPrompt".into(),
                    message,
                });
            }
        }
        (false, None)
    }

    pub(super) fn update_agy_running_action_summary(&mut self, local_tid: &str, summary: String, now: i64) {
        let action_summary = crate::model::compact_action_summary(&summary);
        if action_summary.is_empty() {
            return;
        }
        if self
            .pending_agy_interactions
            .values()
            .any(|p| p.local_thread_id == local_tid)
        {
            return;
        }
        let metrics = if let Some(turn) = self.active_agy_turns.get_mut(local_tid) {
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

    pub(super) fn flush_agy_thought_block(&mut self, local_tid: &str, now: i64) {
        let pending = self.active_agy_turns.get_mut(local_tid).and_then(|turn| {
            let item_id = turn.active_thought_item_id.take()?;
            let text = std::mem::take(&mut turn.in_flight_thought)
                .finish(None)
                .visible_text;
            (!text.trim().is_empty()).then_some((item_id, text))
        });
        if let Some((item_id, text)) = pending {
            let rec = ToolCallRecord {
                id: item_id,
                category: ToolCategory::Agent,
                tool_name: "reasoning".to_string(),
                summary: "agy 思考过程".to_string(),
                status: ToolStatus::Succeeded,
                line_count: Some(text.lines().count()),
                duration_ms: None,
                payload: ToolPayload::Text { detail: text },
                expanded: false,
            };
            let item = TranscriptItem::tool_call(rec);
            if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now)
            {
                if let Some(meta) = blob_meta {
                    self.emit(CoreEvent::PayloadBlobStored { meta });
                }
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    pub(super) fn flush_agy_text_block(&mut self, local_tid: &str, now: i64) {
        let pending = self.active_agy_turns.get_mut(local_tid).and_then(|turn| {
            let item_id = turn.active_text_item_id.take()?;
            let native_message_id = turn.active_text_message_id.take();
            // A split, tool, steer, stop or disconnect flushes only the visible body.
            // Native ACP request IDs increase monotonically. The steer is
            // registered only after flushing the preceding message.
            let owner = turn.in_flight_prompt_ids.iter().max().copied();
            let settled = owner.is_none();
            if let Some(request_id) = owner
                && let Some(filter) = turn
                    .prediction
                    .messages
                    .get_mut(&item_id)
                    .and_then(FilteredText::take_unfinished_frame)
            {
                turn.unfinished_frames.push(AgyUnfinishedFrame {
                    request_id,
                    message_id: native_message_id.clone(),
                    filter,
                    replies: Vec::new(),
                });
            }
            let text = turn.prediction.complete(&item_id, None, settled);
            (!text.trim().is_empty()).then_some((item_id, native_message_id, text))
        });
        self.set_prediction_tail(local_tid, false);
        if let Some((item_id, native_message_id, text)) = pending {
            let has_visible_text = !text.trim().is_empty();
            let ts = crate::store::format_transcript_timestamp_label(now, now);
            let item = TranscriptItem::assistant(item_id.clone(), text, ts, false);
            if let Ok((seq_item, _)) = self.db.upsert_transcript_item(local_tid, &item, now) {
                if let Some(msg_id) = native_message_id.as_deref() {
                    let _ = self.db.set_transcript_item_native_message_id(
                        local_tid, &item_id, msg_id,
                    );
                }
                if let Some(turn) = self.active_agy_turns.get_mut(local_tid) {
                    turn.last_persisted_text_item_id = Some(item_id);
                    if has_visible_text {
                        turn.emitted_assistant_text = true;
                    }
                }
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_string(),
                    item: seq_item,
                });
            }
        }
    }

    pub(super) fn is_stale_agy_stream_event(&self, local_tid: &str) -> bool {
        !self.active_agy_turns.contains_key(local_tid)
            && self
                .agy_aborted_prompt_ids
                .get(local_tid)
                .is_some_and(|ids| !ids.is_empty())
    }

    pub(super) fn handle_agy_disconnect(
        &mut self,
        local_tid: String,
        reason: String,
        recent_stderr: Vec<String>,
        now: i64,
    ) {
        let reason = clean_diagnostic(&reason);
        let had_pending_completion = self
            .agy_wake_observers
            .get(&local_tid)
            .is_some_and(|obs| obs.pending_completion);
        let had_active_bg_or_observer = self
            .agy_background_trackers
            .get(&local_tid)
            .is_some_and(AgyBackgroundTracker::has_active_work)
            || self
                .agy_wake_observers
                .get(&local_tid)
                .is_some_and(AgyWakeObserver::is_observing);
        let settled_deferred_completion = self.finish_deferred_agy_completion(&local_tid, now);
        let had_unsettled_deferred_completion =
            had_pending_completion && !settled_deferred_completion;
        let disconnected_instance_id = self
            .agy_clients
            .get(&local_tid)
            .map(|c| c.client_instance_id().to_string());
        let disconnected_sid = self.agy_session_ids.get(&local_tid).cloned();
        let had_unconfirmed_agy_receipt = self
            .context_runtime
            .in_flight_receipts
            .get(&local_tid)
            .is_some_and(|rec| {
                rec.agy_client_instance_id.is_none()
                    || rec.agy_client_instance_id == disconnected_instance_id
            });
        let unconfirmed_receipt_record = if had_unconfirmed_agy_receipt {
            let receipt_id = self
                .context_runtime
                .in_flight_receipts
                .get(&local_tid)
                .map(|r| r.receipt_id.clone());
            self.settle_in_flight_receipt_on_error(&local_tid, true, now);
            self.context_runtime
                .pending_handoff_carriers
                .remove(&local_tid);
            self.mark_scheduled_run_unknown_acceptance(&local_tid);
            receipt_id.and_then(|id| self.db.get_fact_delivery_receipt(&id).ok().flatten())
        } else {
            None
        };
        if let Some(ref rec) = unconfirmed_receipt_record {
            self.context_runtime
                .pending_unknown_receipts
                .insert(local_tid.clone(), rec.clone());
        }
        let disconnected_harness = self.acp_harness_for_thread(&local_tid, now);
        let is_agy_native = disconnected_harness.is_agy_native();
        let harness_label = disconnected_harness.label();
        self.session_credentials
            .revoke_for_thread(&local_tid, Some(disconnected_harness));
        if let Some(mut client) = self.agy_clients.remove(&local_tid) {
            client.clear_pending_server_requests();
            let _ = client.shutdown(Duration::from_secs(2));
        }
        self.agy_session_ids.remove(&local_tid);
        self.on_long_session_compaction_finished(&local_tid, false, now);
        self.agy_config_options.remove(&local_tid);
        self.agy_available_models.remove(&local_tid);
        self.agy_prompt_image_support.remove(&local_tid);
        self.agy_current_modes.remove(&local_tid);
        self.take_agy_pending_recycle_and_record_mode_restore(&local_tid);
        self.agy_aborted_prompt_ids.remove(&local_tid);
        self.agy_last_activity_at.remove(&local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(&local_tid);
        self.agy_background_trackers.remove(&local_tid);
        self.agy_inflight_tools_by_wire_id.remove(&local_tid);
        self.agy_wake_observers.remove(&local_tid);
        if let Some(lifecycle) = self.agy_lifecycles.get_mut(&local_tid) {
            lifecycle.mark_stopped();
        }
        self.flush_agy_thought_block(&local_tid, now);
        self.flush_agy_text_block(&local_tid, now);
        let turn_opt = self.active_agy_turns.remove(&local_tid);
        self.clear_pending_remote_acp_steer_replies(&local_tid);
        self.clear_child_turn_activity(&local_tid);
        let had_active_agy_turn = turn_opt.is_some();
        self.handle_in_flight_watch_wake_on_disconnect(&local_tid, "agy", &reason, now);
        self.pending_agy_interactions
            .retain(|_, p| p.local_thread_id != local_tid);

        let settled_ids =
            self.settle_thread_pending_interactions(&local_tid, "已随 agy 进程断开结清", now);
        self.settle_running_tools_for_thread(&local_tid, now);

        let metrics = turn_opt
            .map(|t| t.turn_metrics)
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

        let suffix = if recent_stderr.is_empty() {
            String::new()
        } else {
            format!("（{}）", clean_stderr(&recent_stderr))
        };
        let settled_note = if settled_ids.is_empty() {
            String::new()
        } else {
            format!("，已自动结清 {} 项挂起交互", settled_ids.len())
        };
        let _ = self.db.append_journal_event(
            Some(&local_tid),
            "agy.transport.closed",
            &serde_json::json!({
                "reason": reason,
                "settled_interactions": settled_ids.len(),
            })
            .to_string(),
            now,
        );
        self.persist_and_emit_notice(
            &local_tid,
            "agy-disconnected",
            format!("{harness_label} ACP 进程已退出：{reason}{suffix}{settled_note}"),
            now,
        );
        if is_agy_native {
            self.emit_agy_background_status(&local_tid, Some(AgyNativeStatus::Idle));
        }
        if !settled_deferred_completion {
            if had_unconfirmed_agy_receipt {
                // WO-160 (P1-02): Disconnect before ACP acceptance evidence -> mark delegation
                // `UnknownDispatch` (never `Failed`), suppress schedule fallback, expose manual
                // disposal via `DisconnectCheckPending`, and NEVER auto-resend.
                let meta_opt = self.db.get_thread_metadata(&local_tid, now).ok().flatten();
                let check = PendingDisconnectCheck {
                    thread_id: local_tid.clone(),
                    native_session_id: disconnected_sid
                        .or_else(|| meta_opt.as_ref().and_then(|m| m.native_session_id.clone()))
                        .unwrap_or_default(),
                    prompt_text: String::new(),
                    image_sha256s: Vec::new(),
                    images: Vec::new(),
                    expected_turn_id: unconfirmed_receipt_record
                        .as_ref()
                        .and_then(|r| r.request_ref.clone()),
                    prior_turn_id: None,
                    model_id: meta_opt.as_ref().and_then(|m| m.model_id.clone()),
                    thinking_level: meta_opt.as_ref().and_then(|m| m.thinking_level),
                    disconnect_reason: reason.clone(),
                };
                self.pending_disconnect_checks
                    .insert(local_tid.clone(), check.clone());
                self.emit(CoreEvent::DisconnectCheckPending {
                    thread_id: local_tid.clone(),
                    native_session_id: check.native_session_id.clone(),
                    prompt_text: check.display_prompt(),
                    expected_turn_id: check.expected_turn_id.clone(),
                    reason: reason.clone(),
                });
                self.record_delegation_unknown_dispatch_for_child(&local_tid, &reason, now);
                self.settle_scheduled_task_run_for_thread(
                    &local_tid,
                    WatchTerminalOutcome::Failed,
                    Some(&reason),
                    now,
                );
            } else {
                let has_unresolved_delegation = self.resolve_active_delegation_id(&local_tid).is_some();
                let has_target_watch = self.has_any_target_watch(&local_tid);
                if had_active_agy_turn || had_unsettled_deferred_completion {
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Failed,
                        Some(&reason),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Failed,
                        Some(&reason),
                        now,
                    );
                } else if had_active_bg_or_observer || has_unresolved_delegation || has_target_watch {
                    let exit_reason = format!("agy 后台监听或进程异常退出：{reason}");
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Failed,
                        Some(&exit_reason),
                        now,
                    );
                    self.settle_target_watches_unconditionally(
                        &local_tid,
                        WatchTerminalOutcome::Interrupted,
                        Some(&exit_reason),
                        now,
                    );
                }
            }
        }
        self.sample_and_emit_memory();
        self.emit_acp_reclaim_report(
            disconnected_harness,
            Some(&local_tid),
            ReclaimPhase::Idle,
            Vec::new(),
            format!("{harness_label} ACP 进程已退出"),
            false,
        );
    }

    fn agy_tool_fallback_cwd(&self, local_tid: &str, now: i64) -> Option<String> {
        self.db
            .get_thread_working_dir(local_tid)
            .ok()
            .flatten()
            .or_else(|| {
                self.db
                    .get_thread_metadata(local_tid, now)
                    .ok()
                    .flatten()
                    .and_then(|m| self.db.get_project_path(&m.workspace_id).ok().flatten())
            })
    }

    fn agy_tool_item_id(&self, local_tid: &str, wire_id: &str) -> Option<String> {
        self.agy_inflight_tools_by_wire_id
            .get(local_tid)
            .and_then(|tools| tools.get(wire_id))
            .or_else(|| {
                self.active_agy_turns
                    .get(local_tid)?
                    .tools_by_wire_id
                    .get(wire_id)
            })
            .map(|state| state.item_id.clone())
    }

    fn persist_agy_tool_card(&mut self, local_tid: &str, record: ToolCallRecord, now: i64) {
        let item = TranscriptItem::tool_call(record);
        if let Ok((seq_item, blob_meta)) = self.db.upsert_transcript_item(local_tid, &item, now) {
            if let Some(meta) = blob_meta {
                self.emit(CoreEvent::PayloadBlobStored { meta });
            }
            self.emit(CoreEvent::TranscriptItemUpserted {
                thread_id: local_tid.to_string(),
                item: seq_item,
            });
        }
    }

    fn agy_tool_is_tracked(&self, local_tid: &str, item_id: &str) -> bool {
        self.agy_background_trackers
            .get(local_tid)
            .is_some_and(|tracker| {
                tracker
                    .active_tasks()
                    .values()
                    .any(|task| task.tool_item_id == item_id)
                    || tracker
                        .running_subagents()
                        .values()
                        .any(|sub| sub.tool_item_id == item_id)
            })
    }

    fn forget_tracked_agy_tool(&mut self, local_tid: &str, item_id: &str) {
        if let Some(tools) = self.agy_inflight_tools_by_wire_id.get_mut(local_tid) {
            tools.retain(|_, state| state.item_id != item_id);
            if tools.is_empty() {
                self.agy_inflight_tools_by_wire_id.remove(local_tid);
            }
        }
    }

    pub(super) fn settle_idle_agy_tools(&mut self, local_tid: &str, now: i64) {
        let Some(tools) = self.agy_inflight_tools_by_wire_id.remove(local_tid) else {
            return;
        };
        let diff_null_old_is_new = self
            .agy_clients
            .get(local_tid)
            .map(|c| c.profile().diff_null_old_text_is_new_file)
            .unwrap_or(true);
        let fallback_cwd = self.agy_tool_fallback_cwd(local_tid, now);
        for mut state in tools.into_values() {
            state.restore_for_merge(&mut self.db, local_tid, now, None);
            let (mut record, _) = crate::harness::agy::build_acp_tool_call_record(
                &state.item_id,
                &state.update,
                fallback_cwd.as_deref(),
                Some(state.started_at.elapsed().as_millis() as u64),
                diff_null_old_is_new,
            );
            // Idle confirms completion, but supplies neither an exit code nor a confirmed diff.
            record.status = ToolStatus::Succeeded;
            self.persist_agy_tool_card(local_tid, record, now);
        }
    }

    pub(super) fn settle_agy_detached_task_card(
        &mut self,
        local_tid: &str,
        tracked: &TrackedBackgroundTask,
        status: ToolStatus,
        exit_code: Option<i32>,
        final_output: String,
        now: i64,
    ) {
        let duration_ms = Some(tracked.started_at.elapsed().as_millis() as u64);
        let line_count = (!final_output.is_empty()).then(|| final_output.lines().count());
        let record = if tracked.is_command {
            ToolCallRecord {
                id: tracked.tool_item_id.clone(),
                category: ToolCategory::Exec,
                tool_name: tracked.tool_name.clone(),
                summary: tracked.summary.clone(),
                status,
                line_count,
                duration_ms,
                payload: ToolPayload::Command {
                    command: tracked
                        .command
                        .clone()
                        .unwrap_or_else(|| tracked.summary.clone()),
                    output: final_output,
                    exit_code,
                    cwd: tracked.cwd.clone(),
                },
                expanded: false,
            }
        } else {
            ToolCallRecord {
                id: tracked.tool_item_id.clone(),
                category: ToolCategory::Agent,
                tool_name: tracked.tool_name.clone(),
                summary: tracked.summary.clone(),
                status,
                line_count,
                duration_ms,
                payload: ToolPayload::Text {
                    detail: final_output,
                },
                expanded: false,
            }
        };
        self.forget_tracked_agy_tool(local_tid, &record.id);
        self.persist_agy_tool_card(local_tid, record, now);
    }

    fn reconcile_agy_task_cards(
        &mut self,
        local_tid: &str,
        tasks: Vec<TrackedBackgroundTask>,
        empty_list: bool,
        now: i64,
    ) {
        let (event, note) = if empty_list {
            (
                "agy.background_task.reconciled_empty_list",
                "[已通过 manage_task(list) 确认无活跃后台任务并自动核销]",
            )
        } else {
            (
                "agy.background_task.reconciled_idle",
                "[原生会话已持续完全空闲，已核销本地后台任务，未收到退出码]",
            )
        };
        for mut tracked in tasks {
            let mut out = std::mem::take(&mut tracked.accumulated_output);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(note);
            self.settle_agy_detached_task_card(
                local_tid,
                &tracked,
                ToolStatus::Succeeded,
                (empty_list && tracked.is_command).then_some(0),
                out,
                now,
            );
            let _ = self.db.append_journal_event(
                Some(local_tid),
                event,
                &serde_json::json!({ "task_id": tracked.task_id }).to_string(),
                now,
            );
        }
    }

    pub(super) fn settle_agy_subagent_card(
        &mut self,
        local_tid: &str,
        sub: &TrackedSubagent,
        succeeded: bool,
        detail: String,
        now: i64,
    ) {
        let duration_ms = Some(sub.started_at.elapsed().as_millis() as u64);
        let record = ToolCallRecord {
            id: sub.tool_item_id.clone(),
            category: ToolCategory::Agent,
            tool_name: "invoke_subagent".to_string(),
            summary: sub.description.clone(),
            status: if succeeded {
                ToolStatus::Succeeded
            } else {
                ToolStatus::Failed
            },
            line_count: (!detail.is_empty()).then(|| detail.lines().count()),
            duration_ms,
            payload: ToolPayload::Text { detail },
            expanded: false,
        };
        self.forget_tracked_agy_tool(local_tid, &record.id);
        self.persist_agy_tool_card(local_tid, record, now);
    }

    pub(super) fn should_auto_answer_agy_permission(&self, local_tid: &str) -> bool {
        let Some(client) = self.agy_clients.get(local_tid) else {
            return false;
        };
        if !client.launched_with_skip_permissions() {
            return false;
        }
        let persisted_is_skip = self
            .db
            .get_thread_permission_mode(local_tid)
            .ok()
            .flatten()
            .map(|m| AgyModeOption::normalize_mode_id(&m))
            .is_some_and(|m| AgyModeOption::is_dangerously_skip_permissions_mode_id(&m));
        if !persisted_is_skip {
            return false;
        }
        let acp_is_plan = client
            .acp_reported_mode()
            .as_deref()
            .map(AgyModeOption::normalize_mode_id)
            .is_some_and(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_PLAN));
        if acp_is_plan {
            return false;
        }
        let memory_is_plan = self
            .agy_current_modes
            .get(local_tid)
            .is_some_and(|m| m.eq_ignore_ascii_case(crate::model::AGY_MODE_PLAN));
        !memory_is_plan
    }

    fn append_agy_text(
        &mut self,
        local_tid: &str,
        message_id: Option<String>,
        text: String,
        now: i64,
    ) {
        self.flush_agy_thought_block(local_tid, now);
        let split_by_message_id = match (
            self.active_agy_turns
                .get(local_tid)
                .and_then(|t| t.active_text_message_id.as_deref()),
            message_id.as_deref(),
        ) {
            (Some(prev), Some(next)) => prev != next,
            _ => false,
        };
        if split_by_message_id {
            self.flush_agy_text_block(local_tid, now);
        }
        let fallback_id = if self
            .active_agy_turns
            .get(local_tid)
            .and_then(|t| t.active_text_item_id.as_ref())
            .is_none()
        {
            Some(self.next_notice_id("agy-msg"))
        } else {
            None
        };
        let (item_id, native_message_id, first_visible, text, pending) =
            if let Some(turn) = self.active_agy_turns.get_mut(local_tid) {
                if !text.is_empty() {
                    let now_inst = Instant::now();
                    if turn.first_output_at.is_none() {
                        turn.first_output_at = Some(now_inst);
                    }
                    turn.stream_meter.on_text_delta(now_inst);
                }
                let id = match turn.active_text_item_id {
                    Some(ref id) => id.clone(),
                    None => {
                        let new_id = fallback_id.expect("allocated msg id");
                        turn.active_text_item_id = Some(new_id.clone());
                        new_id
                    }
                };
                if let Some(msg_id) = message_id {
                    turn.active_text_message_id = Some(msg_id);
                }
                let first_visible = turn
                    .prediction
                    .messages
                    .get(&id)
                    .is_none_or(|msg| msg.visible.trim_start().is_empty());
                let (delta, pending) = turn.prediction.push(&id, &text);
                (
                    id,
                    turn.active_text_message_id.clone(),
                    first_visible,
                    delta,
                    pending,
                )
            } else {
                return;
            };
        self.set_prediction_tail(local_tid, pending);
        if text.is_empty() {
            return;
        }
        // Peer appends deltas only to an existing item. Allocate its real sequence
        // on the first visible body, never for an empty start or a hidden frame.
        if first_visible {
            let row = TranscriptItem::assistant(item_id.clone(), text.clone(), "刚刚", true);
            if let Ok((mut item, blob)) = self.db.upsert_transcript_item(local_tid, &row, now) {
                if let Some(msg_id) = native_message_id.as_deref() {
                    let _ = self.db.set_transcript_item_native_message_id(
                        local_tid,
                        item.item.id(),
                        msg_id,
                    );
                }
                if let Some(meta) = blob {
                    self.emit(CoreEvent::PayloadBlobStored { meta });
                }
                // SQLite already has the body. Stream subscribers get it once below.
                if let TranscriptItem::AssistantMessage { content, .. } = &mut item.item {
                    content.clear();
                }
                self.emit(CoreEvent::TranscriptItemUpserted {
                    thread_id: local_tid.to_owned(),
                    item,
                });
            }
            self.update_agy_running_action_summary(local_tid, "正在生成回复…".to_string(), now);
        }
        self.emit(CoreEvent::StreamTextDelta {
            thread_id: local_tid.to_owned(),
            item_id,
            delta: text,
        });
    }

    /// Removes all unsettled remote ACP `RequireSteer` replies for `local_tid`; dropping each
    /// handle fails closed with `409 steer_failed` (`WO-211B` R4-P1-01).
    pub(super) fn clear_pending_remote_acp_steer_replies(&mut self, local_tid: &str) {
        self.pending_remote_acp_steer_replies
            .retain(|(tid, _), _| tid != local_tid);
    }

    /// Prunes caller-gone or deadline-expired remote ACP `RequireSteer` replies (`WO-211B`
    /// R4-P1-03 / R5-P1-03):
    /// - Undispatched entries still waiting in `deferred_steers` settle with `409 steer_failed`;
    /// - Already-dispatched in-flight entries in `pending_remote_acp_steer_replies` that reach the
    ///   12s confirmation budget without acceptance or rejection settle with
    ///   `504 steer_timeout_unconfirmed` (never disguised as a confirmed `409 steer_failed`).
    pub(super) fn prune_expired_remote_acp_steer_replies(&mut self) {
        self.pending_remote_acp_steer_replies.retain(|_, reply| {
            if reply.is_caller_gone() {
                reply.disarm_in_place();
                return false;
            }
            true
        });
        let expired_in_flight: Vec<(String, i64)> = self
            .pending_remote_acp_steer_replies
            .iter()
            .filter(|(_, reply)| reply.is_expired())
            .map(|(key, _)| key.clone())
            .collect();
        for key in expired_in_flight {
            if let Some(reply) = self.pending_remote_acp_steer_replies.remove(&key) {
                reply.reply_steer_timeout_unconfirmed(
                    "ACP 插话请求已派发但等待确认超时，远端可能已受理，请核对远端对话后再决定是否重试",
                );
            }
        }
        for turn in self.active_agy_turns.values_mut() {
            let mut empty_deferred = false;
            if let Some((_, prompts)) = turn.deferred_steers.as_mut() {
                let mut idx = 0;
                while idx < prompts.len() {
                    let drop_kind = if prompts[idx].steer_policy == PromptSteerPolicy::RequireSteer
                    {
                        match prompts[idx].pending_remote_reply.as_ref() {
                            Some(reply) if reply.is_caller_gone() => Some(false),
                            Some(reply) if reply.is_expired() => Some(true),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some(send_timeout_err) = drop_kind {
                        let mut removed = prompts.remove(idx);
                        if let Some(reply) = removed.pending_remote_reply.take() {
                            if send_timeout_err {
                                reply.reply_steer_failed("ACP 延迟插话等待超时，未派发");
                            } else {
                                reply.disarm();
                            }
                        }
                    } else {
                        idx += 1;
                    }
                }
                empty_deferred = prompts.is_empty();
            }
            if empty_deferred {
                turn.deferred_steers = None;
            }
        }
    }

    /// Returns `true` when `wire_id` already belongs to a tracked in-flight, completed, plan,
    /// background-task, or native-schedule tool in `local_tid` (`WO-211B` R5-P1-01).
    fn is_known_agy_tool_wire(&self, local_tid: &str, wire_id: &str) -> bool {
        if wire_id.trim().is_empty() {
            return true;
        }
        self.agy_inflight_tools_by_wire_id
            .get(local_tid)
            .is_some_and(|tools| tools.contains_key(wire_id))
            || self
                .active_agy_turns
                .get(local_tid)
                .is_some_and(|turn| turn.tools_by_wire_id.contains_key(wire_id))
            || self
                .agy_background_trackers
                .get(local_tid)
                .is_some_and(|tracker| tracker.has_known_tool_wire(wire_id))
            || self
                .watchdog
                .agy_native_schedule_waits
                .get(local_tid)
                .is_some_and(|waits| waits.contains_key(wire_id))
    }

    /// Confirms an unsettled remote ACP `RequireSteer` reply upon unambiguous server-side stream
    /// acceptance evidence strictly when that steer `request_id` is the sole in-flight ACP prompt
    /// on the matching active session (`WO-211B` R4-P1-01).
    fn confirm_pending_remote_acp_steer_on_sole_stream_evidence(
        &mut self,
        local_tid: &str,
        session_id: &str,
    ) {
        if !session_id.trim().is_empty()
            && self
                .agy_session_ids
                .get(local_tid)
                .is_some_and(|sid| sid != session_id)
        {
            return;
        }
        let sole_req_id = match self.active_agy_turns.get(local_tid) {
            Some(turn)
                if turn.in_flight_prompt_ids.len() == 1 && turn.unfinished_frames.is_empty() =>
            {
                *turn.in_flight_prompt_ids.iter().next().unwrap()
            }
            _ => return,
        };
        if let Some(reply) = self
            .pending_remote_acp_steer_replies
            .remove(&(local_tid.to_string(), sole_req_id))
        {
            if reply.is_caller_gone() {
                reply.disarm();
            } else {
                let latest_seq = self
                    .db
                    .load_transcript_tail(local_tid, 1)
                    .ok()
                    .and_then(|p| p.latest_seq);
                reply.reply_steered(latest_seq);
            }
        }
    }

    /// Settles an unsettled remote ACP `RequireSteer` reply keyed by `(local_tid, request_id)`
    /// when ACP delivers the real JSON-RPC `PromptCompleted` response (`WO-211B` R4-P1-01).
    fn settle_pending_remote_acp_steer_on_prompt_completed(
        &mut self,
        local_tid: &str,
        request_id: i64,
        stop_reason: &str,
        error: Option<&HarnessError>,
    ) {
        let Some(reply) = self
            .pending_remote_acp_steer_replies
            .remove(&(local_tid.to_string(), request_id))
        else {
            return;
        };
        if reply.is_caller_gone() {
            reply.disarm();
            return;
        }
        if let Some(err) = error {
            reply.reply_steer_failed(clean_diagnostic(&err.message));
        } else if stop_reason == "cancelled" {
            reply.reply_steer_failed("ACP 插话请求已取消，未生效");
        } else {
            let latest_seq = self
                .db
                .load_transcript_tail(local_tid, 1)
                .ok()
                .and_then(|p| p.latest_seq);
            reply.reply_steered(latest_seq);
        }
    }

    // Only a matching completion can retire an unfinished frame. A completion
    // for another request can instead identify one of its buffered replies.
    fn settle_agy_frames(
        &mut self,
        local_tid: &str,
        request_id: i64,
        message_id: Option<&str>,
        owner_abort_reason: Option<&str>,
        now: i64,
    ) -> bool {
        let Some(turn) = self.active_agy_turns.get_mut(local_tid) else {
            return false;
        };
        let deferred = turn
            .deferred_steers
            .take_if(|(owner, _)| *owner == request_id);
        let mut ready = Vec::new();
        let mut retired = false;
        turn.unfinished_frames.retain_mut(|frame| {
            if frame.request_id == request_id {
                retired = true;
                // With no authoritative owner ID, any remaining fragment
                // could still be JSON string content. Never replay it.
                if let Some(owner) = message_id {
                    ready.extend(frame.replies.drain(..).filter(|reply| reply.id != owner));
                }
                return false;
            }
            if let Some(pos) = frame
                .replies
                .iter()
                .position(|r| Some(r.id.as_str()) == message_id)
            {
                ready.push(frame.replies.remove(pos));
            }
            true
        });
        for reply in ready {
            self.append_agy_text(local_tid, Some(reply.id), reply.text, now);
        }
        if let Some((_, prompts)) = deferred {
            // Keep the active turn across the handoff. The normal steer path
            // registers the new IDs before the caller checks for terminal state.
            // Preserve the original `PromptSteerPolicy` and remote RPC reply handle
            // (`WO-211B` R2-P1-02 / R4-P1-01..03) so `RequireSteer` never degrades to
            // `Auto`, aborts immediately whenever its owner fails/cancels even if other
            // requests remain in flight, skips dispatch if the remote caller already timed
            // out, and awaits real ACP acceptance/error before replying.
            for mut prompt in prompts {
                if prompt.steer_policy == PromptSteerPolicy::RequireSteer
                    && let Some(reason) = owner_abort_reason
                {
                    if let Some(reply) = prompt.pending_remote_reply.take() {
                        reply.reply_steer_failed(reason);
                    }
                    continue;
                }
                if prompt.steer_policy == PromptSteerPolicy::RequireSteer
                    && let Some(ref reply) = prompt.pending_remote_reply
                {
                    if reply.is_caller_gone() {
                        if let Some(reply) = prompt.pending_remote_reply.take() {
                            reply.disarm();
                        }
                        continue;
                    }
                    if reply.is_expired() {
                        if let Some(reply) = prompt.pending_remote_reply.take() {
                            reply.reply_steer_failed("ACP 延迟插话等待超时，未派发");
                        }
                        continue;
                    }
                }
                let (steered, steer_err) = self.dispatch_agy_prompt_with_policy(
                    &prompt.thread,
                    &prompt.content,
                    prompt.images,
                    prompt.model_id,
                    prompt.thinking_level,
                    prompt.submitted_at,
                    prompt.prediction,
                    prompt.steer_policy,
                    &mut prompt.pending_remote_reply,
                );
                if let Some(reply) = prompt.pending_remote_reply.take() {
                    if steered {
                        reply.reply_steer_failed(
                            "ACP 延迟插话未能关联真实请求 ID，未确认生效",
                        );
                    } else {
                        reply.reply_steer_failed(
                            steer_err.unwrap_or_else(|| {
                                "ACP 延迟插话执行失败，未启动新回合".to_string()
                            }),
                        );
                    }
                }
            }
            return true;
        }
        retired
    }

    fn latest_agy_prompt_seq(&self, thread_id: &str) -> Option<i64> {
        // Ignore autonomous watch/stall prompts just as the desktop store does.
        let mut stmt = self
            .db
            .conn()
            .prepare(
                "SELECT item_seq, payload_json FROM transcript_items
                 WHERE thread_id = ?1 AND item_kind = 'user' ORDER BY item_seq DESC",
            )
            .ok()?;
        let mut rows = stmt.query([thread_id]).ok()?;
        while let Some(row) = rows.next().ok()? {
            let json: String = row.get(1).ok()?;
            let item = serde_json::from_str(&json).ok()?;
            if crate::model::is_user_or_parent_prompt_item(&item) {
                return row.get(0).ok();
            }
        }
        None
    }

    fn emit_agy_plan(
        &self,
        thread_id: String,
        entries: Vec<crate::model::AgyPlanEntry>,
        turn_seq: Option<i64>,
        now: i64,
    ) {
        self.emit(CoreEvent::AgyPlanUpdated {
            thread_id,
            plan: AgyPlanSnapshot {
                entries,
                turn_seq,
                updated_at_ms: now,
            },
        });
    }

    pub(super) fn handle_agy_event(&mut self, local_tid: String, event: AgyEvent) {
        let now = unix_epoch_ms();
        let harness = self.acp_harness_for_thread(&local_tid, now);
        let is_agy_native = harness.is_agy_native();
        let starts_tool = matches!(
            &event,
            AgyEvent::SessionUpdate {
                update: AgySessionUpdate::ToolCall(_),
                ..
            }
        );
        match event {
            AgyEvent::SessionUpdate { session_id, update } => match update {
                AgySessionUpdate::UserText { .. } => {}
                AgySessionUpdate::AgentThought { text, .. } => {
                    if text.is_empty() || self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    // Idle ACP output after foreground turn ended -> arm wake observer (agy only)
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        if is_agy_native && !text.trim().is_empty() {
                            self.agy_wake_observers
                                .entry(local_tid.clone())
                                .or_default()
                                .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                            self.emit_agy_background_status(&local_tid, None);
                        }
                        return;
                    }
                    self.record_child_turn_activity(&local_tid);
                    self.confirm_agy_in_flight_receipt_on_sole_stream_evidence(
                        &local_tid,
                        &session_id,
                        now,
                    );
                    self.confirm_pending_remote_acp_steer_on_sole_stream_evidence(
                        &local_tid,
                        &session_id,
                    );
                    let fallback_id = if self
                        .active_agy_turns
                        .get(&local_tid)
                        .and_then(|t| t.active_thought_item_id.as_ref())
                        .is_none()
                    {
                        Some(self.next_notice_id("agy-thought"))
                    } else {
                        None
                    };
                    let (item_id, first_visible, latest_summary, text) =
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            if !text.is_empty() {
                                let now_inst = Instant::now();
                                if turn.first_output_at.is_none() {
                                    turn.first_output_at = Some(now_inst);
                                }
                                turn.stream_meter.on_reasoning_delta(now_inst);
                            }
                            let id = match turn.active_thought_item_id {
                                Some(ref id) => id.clone(),
                                None => {
                                    let new_id = fallback_id.expect("allocated thought id");
                                    turn.active_thought_item_id = Some(new_id.clone());
                                    new_id
                                }
                            };
                            let first_visible = turn.in_flight_thought.visible.trim_start().is_empty();
                            let text = turn.in_flight_thought.push(&text);
                            if text.is_empty() {
                                return;
                            }
                            let summary = turn
                                .in_flight_thought
                                .visible
                                .lines()
                                .rev()
                                .find(|l| !l.trim().is_empty())
                                .map(|l| format!("思考：{}", l.trim()));
                            (id, first_visible, summary, text)
                        } else {
                            return;
                        };
                    if first_visible {
                        let card_summary = latest_summary
                            .clone()
                            .unwrap_or_else(|| "正在思考…".to_string());
                        let row = TranscriptItem::tool_call(ToolCallRecord {
                            id: item_id.clone(),
                            category: ToolCategory::Agent,
                            tool_name: "reasoning".to_string(),
                            summary: card_summary,
                            status: ToolStatus::Running,
                            line_count: None,
                            duration_ms: None,
                            payload: ToolPayload::Text {
                                detail: text.clone(),
                            },
                            expanded: false,
                        });
                        if let Ok((mut item, blob)) =
                            self.db.upsert_transcript_item(&local_tid, &row, now)
                        {
                            if let Some(meta) = blob {
                                self.emit(CoreEvent::PayloadBlobStored { meta });
                            }
                            // SQLite already has the initial thought body. Stream subscribers get it once below.
                            if let TranscriptItem::ToolCall(rec) = &mut item.item
                                && let ToolPayload::Text { detail } = &mut rec.payload
                            {
                                detail.clear();
                            }
                            self.emit(CoreEvent::TranscriptItemUpserted {
                                thread_id: local_tid.clone(),
                                item,
                            });
                        }
                    }
                    if let Some(summary) = latest_summary {
                        self.update_agy_running_action_summary(&local_tid, summary, now);
                    }
                    self.emit(CoreEvent::ReasoningDelta {
                        thread_id: local_tid,
                        item_id,
                        delta: text,
                        is_summary: false,
                    });
                }
                AgySessionUpdate::AgentText { text, message_id } => {
                    if text.is_empty() || self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if !self.active_agy_turns.contains_key(&local_tid) {
                        if is_agy_native && !text.trim().is_empty() {
                            self.agy_wake_observers
                                .entry(local_tid.clone())
                                .or_default()
                                .observe_activity(self.agy_wake_expect_timeout, Instant::now());
                            self.emit_agy_background_status(&local_tid, None);
                        }
                        return;
                    }
                    self.record_child_turn_activity(&local_tid);
                    self.confirm_agy_in_flight_receipt_on_sole_stream_evidence(
                        &local_tid,
                        &session_id,
                        now,
                    );
                    self.confirm_pending_remote_acp_steer_on_sole_stream_evidence(
                        &local_tid,
                        &session_id,
                    );
                    let turn = self
                        .active_agy_turns
                        .get_mut(&local_tid)
                        .expect("checked active turn");
                    if turn.unfinished_frames.is_empty() {
                        self.append_agy_text(&local_tid, message_id, text, now);
                    } else {
                        for (id, chunk) in turn.route_agy_text(message_id, text) {
                            self.append_agy_text(&local_tid, id, chunk, now);
                        }
                    }
                }
                AgySessionUpdate::ToolCall(incoming) | AgySessionUpdate::ToolUpdate(incoming) => {
                    if self.is_stale_agy_stream_event(&local_tid)
                        || (!session_id.is_empty()
                            && self
                                .agy_session_ids
                                .get(&local_tid)
                                .is_some_and(|sid| sid != &session_id))
                    {
                        return;
                    }
                    let has_turn = self.active_agy_turns.contains_key(&local_tid);
                    // WO-211B (R5-P1-01): Compute whether this event is a strictly brand-new,
                    // unseen, running, non-plan `ToolCall` BEFORE `forget_tool_wire` or tool map
                    // mutations erase historical wire ownership. `ToolUpdate`, historical/known
                    // tool wires, plan updates, and terminal/background tool events must NEVER
                    // confirm a pending remote ACP `RequireSteer`.
                    let can_confirm_remote_acp_steer = has_turn
                        && starts_tool
                        && !incoming.tool_call_id.trim().is_empty()
                        && incoming.tool_status().is_running()
                        && !is_agy_plan_tool_call(&incoming)
                        && !self.is_known_agy_tool_wire(&local_tid, &incoming.tool_call_id);
                    // A fresh foreground tool_call may reuse a previous wire ID.
                    // A tool_call_update must keep the original association.
                    if has_turn
                        && starts_tool
                        && let Some(tracker) = self.agy_background_trackers.get_mut(&local_tid)
                    {
                        tracker.forget_tool_wire(&incoming.tool_call_id);
                    }
                    let tracker = self.agy_background_trackers.get(&local_tid);
                    // A replay's first in_progress frame has no task ID yet. Ignore
                    // both frames before they can reopen observation or a running card.
                    if !has_turn
                        && tracker.is_some_and(|t| t.is_settled_task_wire(&incoming.tool_call_id))
                    {
                        return;
                    }
                    let owner = tracker
                        .and_then(|t| t.plan_prompt_seqs.get(&incoming.tool_call_id))
                        .copied();
                    self.touch_agy_activity(&local_tid);
                    if has_turn {
                        self.record_child_turn_activity(&local_tid);
                        self.confirm_agy_in_flight_receipt_on_sole_stream_evidence(
                            &local_tid,
                            &session_id,
                            now,
                        );
                        if can_confirm_remote_acp_steer {
                            self.confirm_pending_remote_acp_steer_on_sole_stream_evidence(
                                &local_tid,
                                &session_id,
                            );
                        }
                        if (starts_tool || incoming.tool_status().is_running())
                            && let Some(turn) = self.active_agy_turns.get_mut(&local_tid)
                        {
                            // Pause active LLM output timing while tools execute (`WO-152`).
                            turn.stream_meter.pause(Instant::now());
                        }
                    }

                    // V3-12: only the owner survives the turn. Keep the full tool
                    // payload turn-local and offloaded, and never project plan frames as tool cards.
                    if is_agy_plan_tool_call(&incoming) || owner.is_some() {
                        let turn_seq = owner.unwrap_or_else(|| {
                            let seq = self.latest_agy_prompt_seq(&local_tid);
                            self.agy_background_trackers
                                .entry(local_tid.clone())
                                .or_default()
                                .plan_prompt_seqs
                                .insert(incoming.tool_call_id.clone(), seq);
                            seq
                        });
                        let entries = if let Some(turn) = self.active_agy_turns.get_mut(&local_tid)
                        {
                            let wire_id = incoming.tool_call_id.clone();
                            let mut state = if !starts_tool
                                && let Some(mut state) = turn.tools_by_wire_id.remove(&wire_id)
                            {
                                state.restore_for_merge(
                                    &mut self.db,
                                    &local_tid,
                                    now,
                                    Some(&incoming),
                                );
                                state.update.merge_from(incoming);
                                state
                            } else {
                                ActiveAgyToolState {
                                    item_id: String::new(),
                                    update: incoming,
                                    saved_payload: None,
                                    saved_raw_output: false,
                                    started_at: Instant::now(),
                                }
                            };
                            let entries = extract_agy_plan_from_tool_call(&state.update);
                            if let Err(err) = state.offload(Some(turn), None) {
                                eprintln!("Failed to spool agy plan: {err}");
                            }
                            turn.tools_by_wire_id.insert(wire_id, state);
                            entries
                        } else {
                            extract_agy_plan_from_tool_call(&incoming)
                        };
                        if let Some(entries) = entries {
                            self.emit_agy_plan(local_tid, entries, turn_seq, now);
                        }
                        return;
                    }

                    // A late output patch or terminal for a known foreground tool
                    // belongs to the completed turn. It must neither arm a new wake
                    // nor change the thread from Completed back to Running.
                    let finishing_tool = self
                        .agy_wake_observers
                        .get(&local_tid)
                        .is_some_and(|observer| observer.pending_completion)
                        && (incoming.status.is_none() || !incoming.tool_status().is_running())
                        && self
                            .agy_inflight_tools_by_wire_id
                            .get(&local_tid)
                            .is_some_and(|tools| tools.contains_key(&incoming.tool_call_id));
                    self.flush_agy_thought_block(&local_tid, now);
                    self.flush_agy_text_block(&local_tid, now);

                    let wire_id = incoming.tool_call_id.clone();
                    let fallback_cwd = self.agy_tool_fallback_cwd(&local_tid, now);
                    let running = self
                        .agy_inflight_tools_by_wire_id
                        .get_mut(&local_tid)
                        .and_then(|tools| tools.remove(&wire_id));
                    let previous = running.or_else(|| {
                        self.active_agy_turns
                            .get_mut(&local_tid)?
                            .tools_by_wire_id
                            .remove(&wire_id)
                    });
                    let mut state = if let Some(mut existing) = previous {
                        existing.restore_for_merge(&mut self.db, &local_tid, now, Some(&incoming));
                        existing.update.merge_from(incoming);
                        existing
                    } else {
                        ActiveAgyToolState {
                            item_id: self.next_notice_id("agy-tool"),
                            update: incoming,
                            saved_payload: None,
                            saved_raw_output: false,
                            started_at: Instant::now(),
                        }
                    };
                    let merged_update = &state.update;
                    let duration_ms = (!merged_update.tool_status().is_running())
                        .then(|| state.started_at.elapsed().as_millis() as u64);
                    let diff_null_old_is_new = self
                        .agy_clients
                        .get(&local_tid)
                        .map(|c| c.profile().diff_null_old_text_is_new_file)
                        .unwrap_or(true);
                    let (mut record, confirmed_changes) =
                        crate::harness::agy::build_acp_tool_call_record(
                            &state.item_id,
                            merged_update,
                            fallback_cwd.as_deref(),
                            duration_ms,
                            diff_null_old_is_new,
                        );

                    // M3-03: Detect finite detached background tasks, `manage_task(kill)`,
                    // `invoke_subagent`, and `manage_subagents(kill)` on completed tools.
                    // Command/read projections already own this exact text.
                    let other_output;
                    let output_text: &str = match &record.payload {
                        ToolPayload::Command { output, .. } => output.as_str(),
                        ToolPayload::ReadResult { preview, .. } => preview.as_str(),
                        _ => {
                            other_output = extract_tool_output_text(
                                merged_update.raw_output.as_ref(),
                                &merged_update.content,
                            );
                            &other_output
                        }
                    };
                    // ACP also wraps the notice in a single output field (M5-01).
                    // Do not unwrap a command result with exit_code or parse printed JSON.
                    let spawn_output = match merged_update.raw_output.as_ref() {
                        Some(serde_json::Value::Object(fields)) if fields.len() == 1 => fields
                            .get("output")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or(""),
                        _ => output_text,
                    };
                    let native_sid = self.agy_session_ids.get(&local_tid).cloned();
                    let tool_succeeded = merged_update.tool_status().is_succeeded();
                    let tool_failed = merged_update.tool_status() == ToolStatus::Failed;
                    let empty_list = is_agy_native
                        && tool_succeeded
                        && crate::harness::agy_background::is_manage_task_list_empty(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                            output_text,
                        );
                    let detected = if is_agy_native && tool_succeeded {
                        detect_agy_background_task(
                            merged_update.display_name(),
                            merged_update.kind.as_deref(),
                            merged_update.args.as_ref(),
                            spawn_output,
                            native_sid.as_deref(),
                        )
                    } else {
                        None
                    };
                    let replay = detected.as_ref().is_some_and(|task| {
                        self.agy_background_trackers
                            .get(&local_tid)
                            .is_some_and(|tracker| {
                                !tracker
                                    .can_track_task(&task.task_id, task.timer_duration.is_some())
                            })
                    });
                    if is_agy_native
                        && !finishing_tool
                        && !replay
                        && !self.active_agy_turns.contains_key(&local_tid)
                    {
                        // Poll once for the idle transition without adding a new 90s
                        // wait for an empty list. Preserve any previous wake deadline.
                        let window = if empty_list {
                            Duration::ZERO
                        } else {
                            self.agy_wake_expect_timeout
                        };
                        self.agy_wake_observers
                            .entry(local_tid.clone())
                            .or_default()
                            .observe_activity(window, Instant::now());
                    }

                    if let Some(detected) = detected {
                        let (is_command, command, cwd) = match &record.payload {
                            ToolPayload::Command { command, cwd, .. }
                                if detected.timer_duration.is_none() =>
                            {
                                (true, Some(command.clone()), cwd.clone())
                            }
                            _ => (false, None, fallback_cwd.clone()),
                        };
                        let tracked = TrackedBackgroundTask {
                            task_id: detected.task_id.clone(),
                            task_number: detected.task_number.clone(),
                            tool_item_id: record.id.clone(),
                            tool_name: record.tool_name.clone(),
                            summary: record.summary.clone(),
                            command,
                            cwd,
                            is_command,
                            timer_duration: detected.timer_duration,
                            spawned_at: Instant::now(),
                            log_offset: 0,
                            accumulated_output: output_text.to_owned(),
                            started_at: state.started_at,
                        };
                        if self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .track_wire_task(&wire_id, tracked)
                        {
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.background_task.tracked",
                                &serde_json::json!({
                                    "task_id": detected.task_id,
                                    "task_number": detected.task_number,
                                    "tool_item_id": record.id,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if is_agy_native
                        && tool_succeeded
                        && let Some(killed_task_id) = extract_killed_background_task_id(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                        )
                    {
                        let removed = self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .kill_task(&killed_task_id);
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.background_task.killed",
                            &serde_json::json!({ "task_id": killed_task_id }).to_string(),
                            now,
                        );
                        if let Some(tracked) = removed {
                            let mut out = tracked.accumulated_output.clone();
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            out.push_str("[已通过 manage_task(kill) 终止后台任务]");
                            self.settle_agy_detached_task_card(
                                &local_tid,
                                &tracked,
                                ToolStatus::Failed,
                                Some(1),
                                out,
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if empty_list {
                        let cleared = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .map(AgyBackgroundTracker::clear_all_tasks)
                            .unwrap_or_default();
                        if !cleared.is_empty() {
                            self.reconcile_agy_task_cards(&local_tid, cleared, true, now);
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if is_agy_native
                        && !tool_failed
                        && let Some(sub) = detect_agy_subagent_spawn(
                            merged_update.display_name(),
                            merged_update.title.as_deref(),
                            merged_update.args.as_ref(),
                            merged_update.raw_output.as_ref(),
                            output_text,
                        )
                    {
                        let tracked_sub = TrackedSubagent {
                            subagent_id: sub.subagent_id.clone(),
                            tool_item_id: record.id.clone(),
                            description: sub.description.clone(),
                            role: sub.role.clone(),
                            started_at: state.started_at,
                        };
                        if self
                            .agy_background_trackers
                            .entry(local_tid.clone())
                            .or_default()
                            .track_subagent(tracked_sub)
                        {
                            let _ = self.db.append_journal_event(
                                Some(&local_tid),
                                "agy.subagent.tracked",
                                &serde_json::json!({
                                    "subagent_id": sub.subagent_id,
                                    "description": sub.description,
                                    "tool_item_id": record.id,
                                })
                                .to_string(),
                                now,
                            );
                            self.emit_agy_background_status(&local_tid, None);
                        }
                    } else if is_agy_native
                        && tool_succeeded
                        && let Some(killed_subs) = extract_killed_subagents(
                            merged_update.display_name(),
                            merged_update.args.as_ref(),
                        )
                    {
                        let removed = self
                            .agy_background_trackers
                            .get_mut(&local_tid)
                            .map(|tracker| tracker.kill_subagents(&killed_subs))
                            .unwrap_or_default();
                        for sub in removed {
                            self.settle_agy_subagent_card(
                                &local_tid,
                                &sub,
                                false,
                                format!("子代理 {} 已通过 manage_subagents 终止", sub.subagent_id),
                                now,
                            );
                        }
                        self.emit_agy_background_status(&local_tid, None);
                    }

                    // A later ACP update may omit the spawn marker. Only the tracker
                    // can settle a card it owns, even after the foreground call completes.
                    if !record.status.is_running()
                        && self.agy_tool_is_tracked(&local_tid, &record.id)
                    {
                        record.status = ToolStatus::Running;
                        record.duration_ms = None;
                        if let ToolPayload::Command { exit_code, .. } = &mut record.payload {
                            *exit_code = None;
                        }
                    }
                    if record.status.is_running() {
                        let native_schedule_duration =
                            extract_agy_native_schedule_duration(merged_update);
                        let first_schedule_hint = if let Some(dur) = native_schedule_duration {
                            self.register_agy_native_schedule_wait(
                                &local_tid,
                                &wire_id,
                                dur,
                                state.started_at,
                            )
                        } else {
                            false
                        };
                        if !finishing_tool || self.agy_tool_is_tracked(&local_tid, &record.id) {
                            let summary = if let Some(dur) = native_schedule_duration {
                                format!(
                                    "等待原生 schedule 定时（{}s）· 建议改用 p4d-cli schedule wake 异步定时唤醒",
                                    dur.as_secs().max(1)
                                )
                            } else {
                                merged_update.running_action_summary()
                            };
                            self.update_agy_running_action_summary(&local_tid, summary, now);
                        }
                        if first_schedule_hint
                            && let Some(dur) = native_schedule_duration
                        {
                            self.persist_and_emit_notice(
                                &local_tid,
                                "agy-native-schedule-hint",
                                format!(
                                    "检测到 agy 原生阻塞式 schedule 定时（{}s）；倒计时宽限期内已免除看门狗误报，建议改用 Pocket4D 异步定时唤醒（p4d-cli schedule wake）。",
                                    dur.as_secs().max(1)
                                ),
                                now,
                            );
                        }
                        let running = self.agy_inflight_tools_by_wire_id.get(&local_tid);
                        if let Err(err) = state.offload(None, running) {
                            eprintln!("Failed to spool running agy tool: {err}");
                        }
                        self.agy_inflight_tools_by_wire_id
                            .entry(local_tid.clone())
                            .or_default()
                            .insert(wire_id, state);
                    } else {
                        self.clear_agy_native_schedule_wait(&local_tid, &wire_id);
                        if self
                            .agy_inflight_tools_by_wire_id
                            .get(&local_tid)
                            .is_some_and(HashMap::is_empty)
                        {
                            self.agy_inflight_tools_by_wire_id.remove(&local_tid);
                        }
                        // Keep same-turn follow-up output and permission links on the original card.
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            if let Err(err) = state.offload(Some(turn), None) {
                                eprintln!("Failed to spool completed agy tool: {err}");
                            }
                            turn.tools_by_wire_id.insert(wire_id, state);
                        }
                    }
                    self.persist_agy_tool_card(&local_tid, record, now);
                    if !confirmed_changes.is_empty() {
                        let (merged, changed) = if let Some(turn) =
                            self.active_agy_turns.get_mut(&local_tid)
                        {
                            let next = merge_confirmed_diff_files(
                                &turn.confirmed_file_changes,
                                &confirmed_changes,
                            );
                            let diff_changed = turn.confirmed_file_changes != next;
                            turn.confirmed_file_changes = next.clone();
                            (next, diff_changed)
                        } else {
                            let existing = self
                                .db
                                .load_thread_turn_changes(&local_tid)
                                .unwrap_or_default();
                            let next = merge_confirmed_diff_files(&existing, &confirmed_changes);
                            let diff_changed = existing != next;
                            (next, diff_changed)
                        };
                        if changed && !merged.is_empty() {
                            let _ = self.db.update_thread_turn_changes(
                                &local_tid,
                                &merged,
                                Some(true),
                                now,
                            );
                            self.emit(CoreEvent::TurnChangesUpdated {
                                thread_id: local_tid,
                                changes: merged,
                            });
                        }
                    }
                }
                AgySessionUpdate::UsageContext { used, size } => {
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }
                    let (metrics, host_ttft_ms) =
                        if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                            turn.turn_metrics.context_used_tokens = Some(used);
                            if size > 0 {
                                turn.turn_metrics.context_window_tokens = Some(size);
                            }
                            let ttft = turn.first_output_at.map(|t| {
                                t.saturating_duration_since(turn.started_at).as_millis() as u64
                            });
                            (turn.turn_metrics.clone(), ttft)
                        } else {
                            let mut existing = self
                                .db
                                .get_thread_metadata(&local_tid, now)
                                .ok()
                                .flatten()
                                .map(|t| t.turn_metrics)
                                .unwrap_or_else(TurnMetrics::empty);
                            existing.context_used_tokens = Some(used);
                            if size > 0 {
                                existing.context_window_tokens = Some(size);
                            }
                            (existing, None)
                        };
                    let active_model_id = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .and_then(|t| t.model_id);
                    let previous_usage = self
                        .db
                        .load_thread_usage_metrics(&local_tid)
                        .ok()
                        .flatten();
                    let obs = AgyTurnObservation {
                        active_model_id,
                        acp_context_used: Some(used),
                        acp_context_window: (size > 0).then_some(size),
                        prompt_usage: None,
                        host_ttft_ms,
                        host_stream_duration_ms: None,
                        turn_duration_ms: None,
                        previous_usage,
                        is_turn_completion: false,
                    };
                    let _ = self.db.update_thread_turn_metrics(&local_tid, &metrics, now);
                    self.emit(CoreEvent::TurnMetricsUpdated {
                        thread_id: local_tid.clone(),
                        turn_metrics: metrics,
                    });
                    if is_agy_native {
                        self.schedule_agy_usage_collect(&local_tid, obs, now);
                    }
                }
                AgySessionUpdate::ConfigUpdate { config_options } => {
                    if !config_options.is_empty() {
                        self.handle_agy_config_update(
                            &local_tid,
                            harness,
                            is_agy_native,
                            config_options,
                            now,
                        );
                    }
                }
                AgySessionUpdate::ModeUpdate { current_mode_id } => {
                    // P1-R13-04: Ignore late `ModeUpdate` notifications from a pending-recycle
                    // client that dispatched `session/set_mode` so a rolled-back/stale mode never
                    // mutates memory, SQLite, journal, or emits `SessionModeUpdated`.
                    if self
                        .agy_pending_recycle_threads
                        .get(&local_tid)
                        .is_some_and(|state| state.isolate_mode_updates)
                    {
                        return;
                    }
                    let normalized = AgyModeOption::normalize_mode_id(&current_mode_id);
                    if !normalized.is_empty() {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            client.set_acp_reported_mode(Some(&normalized));
                        }
                        let active_is_skip = self
                            .agy_current_modes
                            .get(&local_tid)
                            .is_some_and(|m| {
                                AgyModeOption::is_dangerously_skip_permissions_mode_id(m)
                            })
                            || self
                                .db
                                .get_thread_permission_mode(&local_tid)
                                .ok()
                                .flatten()
                                .is_some_and(|m| {
                                    AgyModeOption::is_dangerously_skip_permissions_mode_id(&m)
                                });
                        let launched_with_skip = self
                            .agy_clients
                            .get(&local_tid)
                            .is_some_and(AgyClient::launched_with_skip_permissions);
                        if active_is_skip
                            && launched_with_skip
                            && normalized.eq_ignore_ascii_case(crate::model::AGY_MODE_DEFAULT)
                        {
                            self.agy_current_modes.insert(
                                local_tid,
                                crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.to_string(),
                            );
                            return;
                        }
                        // P1-R7-01 / P1-R7-02: Treat trailing identical `ModeUpdate` payloads
                        // arriving after commit & guard release as an idempotent no-op.
                        if self
                            .agy_current_modes
                            .get(&local_tid)
                            .is_some_and(|cur| cur.eq_ignore_ascii_case(&normalized))
                        {
                            return;
                        }
                        self.agy_current_modes
                            .insert(local_tid.clone(), normalized.clone());
                        let _ = self
                            .db
                            .update_thread_permission_mode(&local_tid, Some(&normalized), now);
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.mode.updated",
                            &serde_json::json!({ "mode_id": normalized }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::SessionModeUpdated {
                            thread_id: local_tid,
                            mode_id: normalized,
                        });
                    }
                }
                AgySessionUpdate::SessionInfo { title } => {
                    if let Some(title) = title
                        .map(|s| clean_harness_text(&s))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        && self
                            .db
                            .update_thread_title(&local_tid, &title, now)
                            .unwrap_or(false)
                    {
                        let _ = self.db.append_journal_event(
                            Some(&local_tid),
                            "agy.session.info",
                            &serde_json::json!({ "title": title }).to_string(),
                            now,
                        );
                        self.emit(CoreEvent::ThreadTitleUpdated {
                            thread_id: local_tid,
                            title,
                        });
                    }
                }
                AgySessionUpdate::Plan { entries } => {
                    if self.is_stale_agy_stream_event(&local_tid) {
                        return;
                    }
                    self.touch_agy_activity(&local_tid);
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }
                    let turn_seq = self.latest_agy_prompt_seq(&local_tid);
                    self.emit_agy_plan(local_tid, entries, turn_seq, now);
                }
                AgySessionUpdate::AvailableCommands { commands } => {
                    if self.is_stale_agy_stream_event(&local_tid) || !is_agy_native {
                        return;
                    }
                    let normalized = crate::model::normalize_agy_slash_commands(commands);
                    let workspace_id = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|t| t.workspace_id)
                        .unwrap_or_default();
                    if !workspace_id.trim().is_empty() {
                        let _ = self
                            .db
                            .save_agy_workspace_commands(&workspace_id, &normalized, now);
                    }
                    self.emit(CoreEvent::AgyCommandsUpdated {
                        workspace_id,
                        thread_id: Some(local_tid),
                        commands: normalized,
                    });
                }
                AgySessionUpdate::Other { .. } => {}
            },
            AgyEvent::PermissionRequested(req) => {
                if self.is_stale_agy_stream_event(&local_tid) {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyPermissionRequest::cancel_response(),
                        );
                    }
                    return;
                }
                self.confirm_pending_remote_acp_steer_on_sole_stream_evidence(
                    &local_tid,
                    &req.session_id,
                );
                let thread_cwd = self
                    .db
                    .get_thread_working_dir(&local_tid)
                    .ok()
                    .flatten()
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .and_then(|m| self.db.get_project_path(&m.workspace_id).ok().flatten())
                    });
                let blocked_reason = [
                    req.command.as_deref(),
                    req.description.as_deref(),
                    req.tool_title.as_deref(),
                ]
                .into_iter()
                .flatten()
                .find_map(|cmd| {
                    crate::delegation::detect_forbidden_git_worktree_add_command(
                        &self.db,
                        cmd,
                        req.cwd.as_deref(),
                        thread_cwd.as_deref(),
                    )
                });
                if let Some(reason) = blocked_reason {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let reply = req.build_response(&InteractionResolution::Rejected {
                            note: Some(reason.clone()),
                        });
                        let _ = client.reply_server_request(&req.request_key, reply);
                    }
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "worktree.policy.blocked",
                        &serde_json::json!({
                            "harness": "agy",
                            "tool_name": req.tool_name,
                            "command": req.command,
                            "cwd": req.cwd,
                            "reason": reason,
                        })
                        .to_string(),
                        now,
                    );
                    self.persist_and_emit_notice(
                        &local_tid,
                        "worktree-policy-blocked",
                        reason,
                        now,
                    );
                    return;
                }
                if self.should_auto_answer_agy_permission(&local_tid)
                    && let Some(option_id) = req.select_auto_allow_option_id()
                {
                    let option_id_owned = option_id.to_string();
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyPermissionRequest::selected_response(&option_id_owned),
                        );
                    }
                    self.touch_agy_activity(&local_tid);
                    if self.active_agy_turns.contains_key(&local_tid) {
                        self.record_child_turn_activity(&local_tid);
                    }
                    let _ = self.db.append_journal_event(
                        Some(&local_tid),
                        "agy.permission.auto_approved",
                        &serde_json::json!({
                            "tool_name": req.tool_name,
                            "option_id": option_id_owned,
                            "command": req.command,
                        })
                        .to_string(),
                        now,
                    );
                    return;
                }
                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                    turn.stream_meter.pause(Instant::now());
                }
                if self.active_agy_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let related_tool_id = req
                    .tool_call_id
                    .as_deref()
                    .and_then(|wid| self.agy_tool_item_id(&local_tid, wid));
                let interaction_id = self.next_notice_id("agy-ui");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), related_tool_id);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_agy_interactions.insert(
                            interaction_id,
                            PendingAgyInteraction {
                                local_thread_id: local_tid,
                                request_key: req.request_key.clone(),
                                kind: PendingAgyInteractionKind::Permission(req),
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyPermissionRequest::cancel_response(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyPermissionRequest::cancel_response(),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "AgyPermissionRequested".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            AgyEvent::ElicitationRequested(req) => {
                if self.is_stale_agy_stream_event(&local_tid) {
                    if let Some(client) = self.agy_clients.get(&local_tid) {
                        let _ = client.reply_server_request(
                            &req.request_key,
                            AgyElicitationRequest::cancel_response(),
                        );
                    }
                    return;
                }
                self.confirm_pending_remote_acp_steer_on_sole_stream_evidence(
                    &local_tid,
                    &req.session_id,
                );
                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                    turn.stream_meter.pause(Instant::now());
                }
                if self.active_agy_turns.contains_key(&local_tid) {
                    self.record_child_turn_activity(&local_tid);
                }
                let related_tool_id = req
                    .tool_call_id
                    .as_deref()
                    .and_then(|wid| self.agy_tool_item_id(&local_tid, wid));
                let interaction_id = self.next_notice_id("agy-ui");
                let (card, pending_ref) =
                    req.to_interaction_card(interaction_id.clone(), related_tool_id);
                let transcript_item =
                    TranscriptItem::interaction(format!("item-{interaction_id}"), card);
                match self.db.record_pending_interaction(
                    &local_tid,
                    &transcript_item,
                    pending_ref,
                    now,
                ) {
                    Ok(Some((updated_thread, seq_item))) => {
                        self.pending_agy_interactions.insert(
                            interaction_id,
                            PendingAgyInteraction {
                                local_thread_id: local_tid,
                                request_key: req.request_key.clone(),
                                kind: PendingAgyInteractionKind::Elicitation(req),
                            },
                        );
                        self.emit(CoreEvent::InteractionRequested {
                            updated_thread,
                            item: seq_item,
                        });
                    }
                    Ok(None) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyElicitationRequest::cancel_response(),
                            );
                        }
                    }
                    Err(err) => {
                        if let Some(client) = self.agy_clients.get(&local_tid) {
                            let _ = client.reply_server_request(
                                &req.request_key,
                                AgyElicitationRequest::cancel_response(),
                            );
                        }
                        self.emit(CoreEvent::Error {
                            operation: "AgyElicitationRequested".into(),
                            message: err.to_string(),
                        });
                    }
                }
            }
            AgyEvent::ServerRequestRejected { method, reason, .. } => {
                let reason = clean_diagnostic(&reason);
                let notice_text =
                    format!("暂未支持的 agy 双向请求 `{method}`（已返回 -32601）：{reason}");
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.server_request.rejected",
                    &serde_json::json!({
                        "method": method,
                        "reason": reason,
                    })
                    .to_string(),
                    now,
                );
                self.persist_and_emit_notice(
                    &local_tid,
                    "agy-srvreq-unsupported",
                    notice_text,
                    now,
                );
            }
            AgyEvent::PromptCompleted {
                request_id,
                stop_reason,
                usage,
                message_id,
                error,
                ..
            } => {
                let live_instance_id = self
                    .agy_clients
                    .get(&local_tid)
                    .map(|c| c.client_instance_id().to_string());
                if let Some(aborted) = self.agy_aborted_prompt_ids.get_mut(&local_tid)
                    && aborted.remove(&request_id)
                {
                    if aborted.is_empty() {
                        self.agy_aborted_prompt_ids.remove(&local_tid);
                    }
                    if let Some(reply) = self
                        .pending_remote_acp_steer_replies
                        .remove(&(local_tid.clone(), request_id))
                    {
                        reply.reply_steer_failed("ACP 活跃回合已取消，插话未生效");
                    }
                    let settled_initial = self.settle_agy_in_flight_receipt_on_prompt_error(
                        &local_tid,
                        live_instance_id.as_deref(),
                        request_id,
                        context_sync::InFlightReceiptSettlementKind::ExplicitCancel,
                        now,
                    );
                    if settled_initial {
                        let _ = self.revert_in_flight_watch_wake_to_pending(
                            &local_tid,
                            "agy 回合已取消",
                            now,
                        );
                    }
                    self.advance_agy_wake_baseline(&local_tid);
                    return;
                }

                if let Some(turn) = self.active_agy_turns.get_mut(&local_tid)
                    && !turn.in_flight_prompt_ids.remove(&request_id)
                {
                    return;
                }
                self.settle_pending_remote_acp_steer_on_prompt_completed(
                    &local_tid,
                    request_id,
                    &stop_reason,
                    error.as_ref(),
                );
                // WO-160 (P1-02, R2-P1-02, R3-P1-01): Settle the staged Agy receipt strictly on
                // real ACP response for the owning `(client_instance_id, initial_request_id)`
                // BEFORE intermediate steer early returns; distinguish explicit cancel from
                // explicit rejection so cancelled handoffs are cleared permanently without
                // restaging, while preserving Watch recovery for both paths.
                let mut initial_unknown_acceptance = false;
                if let Some(ref err) = error {
                    let is_unknown = is_unknown_acceptance_transport_error(err);
                    let kind = if is_unknown {
                        context_sync::InFlightReceiptSettlementKind::UnknownAcceptance
                    } else {
                        context_sync::InFlightReceiptSettlementKind::ExplicitRejection
                    };
                    let settled_initial = self.settle_agy_in_flight_receipt_on_prompt_error(
                        &local_tid,
                        live_instance_id.as_deref(),
                        request_id,
                        kind,
                        now,
                    );
                    if settled_initial {
                        let err_msg = clean_diagnostic(&err.message);
                        if is_unknown {
                            initial_unknown_acceptance = true;
                            self.mark_scheduled_run_unknown_acceptance(&local_tid);
                            self.fail_in_flight_watch_wake_undeliverable(
                                &local_tid,
                                &err_msg,
                                now,
                            );
                        } else {
                            let _ = self.revert_in_flight_watch_wake_to_pending(
                                &local_tid,
                                &err_msg,
                                now,
                            );
                        }
                    }
                } else if stop_reason == "cancelled" {
                    let settled_initial = self.settle_agy_in_flight_receipt_on_prompt_error(
                        &local_tid,
                        live_instance_id.as_deref(),
                        request_id,
                        context_sync::InFlightReceiptSettlementKind::ExplicitCancel,
                        now,
                    );
                    if settled_initial {
                        let _ = self.revert_in_flight_watch_wake_to_pending(
                            &local_tid,
                            "agy 回合已取消",
                            now,
                        );
                    }
                } else {
                    let workspace_id = self
                        .db
                        .get_thread_metadata(&local_tid, now)
                        .ok()
                        .flatten()
                        .map(|m| m.workspace_id)
                        .unwrap_or_default();
                    if !workspace_id.is_empty() {
                        let sid_owned = self.agy_session_ids.get(&local_tid).cloned();
                        let _ = self.confirm_agy_in_flight_receipt_if_matching(
                            &local_tid,
                            &workspace_id,
                            live_instance_id.as_deref(),
                            Some(request_id),
                            sid_owned.as_deref(),
                            message_id.as_deref(),
                            now,
                        );
                    }
                }
                // Do not bind a late completion for the detached text block to
                // the new message that replaced it after a steer.
                let owner_abort_reason: Option<String> = if let Some(ref err) = error {
                    Some(clean_diagnostic(&err.message))
                } else if stop_reason == "cancelled" {
                    Some("ACP 活跃回合已取消，延迟插话未生效".to_string())
                } else {
                    None
                };
                let retired = self.settle_agy_frames(
                    &local_tid,
                    request_id,
                    message_id.as_deref(),
                    owner_abort_reason.as_deref(),
                    now,
                );
                let message_id = message_id.filter(|_| !retired);
                if let Some(turn) = self.active_agy_turns.get_mut(&local_tid) {
                    if !turn.in_flight_prompt_ids.is_empty()
                        || error.is_some()
                        || stop_reason != "end_turn"
                    {
                        turn.prediction.disable();
                    }
                    if let Some(ref msg_id) = message_id
                        && turn.active_text_message_id.is_none()
                    {
                        turn.active_text_message_id = Some(msg_id.clone());
                    }
                    if let Some(ref u) = usage
                        && turn.turn_metrics.context_used_tokens.is_none()
                        && let Some(tokens) = u.total_tokens.or(u.input_tokens)
                    {
                        turn.turn_metrics.context_used_tokens = Some(tokens);
                    }
                    if !turn.in_flight_prompt_ids.is_empty() {
                        // Even on intermediate steered prompt completions, commit any reported
                        // ACP usage immediately so per-turn fees & TPS are never lost (`R-007`, `WO-152`).
                        let steered_window = turn.stream_meter.take_window(Instant::now());
                        let host_stream_window =
                            (steered_window.duration_ms > 0).then_some(steered_window);
                        let mut steered_delta: Option<(Option<String>, u64, u64)> = None;
                        if let Some(ref u) = usage {
                            let active_model_id = turn.executed_model_id.clone().or_else(|| {
                                self.db
                                    .get_thread_metadata(&local_tid, now)
                                    .ok()
                                    .flatten()
                                    .and_then(|t| t.model_id)
                            });
                            let previous_usage = self
                                .db
                                .load_thread_usage_metrics(&local_tid)
                                .ok()
                                .flatten();
                            let prev_cost = previous_usage
                                .as_ref()
                                .and_then(|p| p.estimated_cost_micros)
                                .unwrap_or(0);
                            let prev_tokens = previous_usage
                                .as_ref()
                                .and_then(|p| p.total_tokens)
                                .unwrap_or(0);
                            let committed = apply_agy_acp_turn_completion_with_window(
                                previous_usage,
                                active_model_id.as_deref(),
                                turn.turn_metrics.context_used_tokens,
                                turn.turn_metrics.context_window_tokens,
                                Some(u),
                                None,
                                host_stream_window,
                                None,
                                &self.price_catalog,
                            );
                            if !committed.is_empty() {
                                let delta_cost = committed
                                    .estimated_cost_micros
                                    .unwrap_or(0)
                                    .saturating_sub(prev_cost);
                                let delta_tokens = committed
                                    .total_tokens
                                    .unwrap_or(0)
                                    .saturating_sub(prev_tokens);
                                if delta_cost > 0 || delta_tokens > 0 {
                                    steered_delta =
                                        Some((active_model_id, delta_cost, delta_tokens));
                                }
                                let gen_entry = self
                                    .agy_usage_generations
                                    .entry(local_tid.clone())
                                    .or_insert(0);
                                *gen_entry = gen_entry.saturating_add(1);
                                let _ = self
                                    .db
                                    .update_thread_usage_metrics(&local_tid, &committed);
                                let usage_permille = committed.context_usage_permille;
                                self.emit(CoreEvent::ThreadUsageUpdated {
                                    thread_id: local_tid.clone(),
                                    usage: committed,
                                });
                                self.on_long_session_usage_updated(&local_tid, usage_permille, now);
                            }
                        }
                        if let Some((mid, d_cost, d_tokens)) = steered_delta {
                            self.record_turn_cost_into_quota_backcalc(
                                harness,
                                mid.as_deref(),
                                d_cost,
                                d_tokens,
                                now,
                            );
                        }
                        self.record_child_turn_activity(&local_tid);
                        return;
                    }
                }

                self.flush_agy_thought_block(&local_tid, now);
                self.flush_agy_text_block(&local_tid, now);
                let mut finished_turn = self.active_agy_turns.remove(&local_tid);
                self.clear_pending_remote_acp_steer_replies(&local_tid);
                self.advance_agy_wake_baseline(&local_tid);
                self.clear_child_turn_activity(&local_tid);
                if let (Some(msg_id), Some(item_id)) = (
                    message_id.as_deref(),
                    finished_turn
                        .as_ref()
                        .and_then(|t| t.last_persisted_text_item_id.as_deref()),
                ) {
                    let _ = self.db.set_transcript_item_native_message_id(
                        &local_tid, item_id, msg_id,
                    );
                }
                self.touch_agy_activity(&local_tid);

                let mut metrics = finished_turn
                    .as_ref()
                    .map(|t| t.turn_metrics.clone())
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .map(|t| t.turn_metrics)
                    })
                    .unwrap_or_else(TurnMetrics::empty);
                if let Some(ref turn) = finished_turn {
                    metrics.elapsed_secs = Some(turn.started_at.elapsed().as_secs());
                }

                // Collect & persist complete agy usage, performance, cache, and cost metrics.
                let completed_instant = Instant::now();
                let active_model_id = finished_turn
                    .as_ref()
                    .and_then(|t| t.executed_model_id.clone())
                    .or_else(|| {
                        self.db
                            .get_thread_metadata(&local_tid, now)
                            .ok()
                            .flatten()
                            .and_then(|t| t.model_id)
                    });
                let previous_usage = self
                    .db
                    .load_thread_usage_metrics(&local_tid)
                    .ok()
                    .flatten();
                let prev_cost = previous_usage
                    .as_ref()
                    .and_then(|p| p.estimated_cost_micros)
                    .unwrap_or(0);
                let prev_tokens = previous_usage
                    .as_ref()
                    .and_then(|p| p.total_tokens)
                    .unwrap_or(0);
                let prev_timed_ms = previous_usage
                    .as_ref()
                    .and_then(|p| p.session_timed_output_ms)
                    .unwrap_or(0);
                let (host_ttft_ms, host_stream_window, turn_duration_ms) =
                    if let Some(ref mut turn) = finished_turn {
                        let total_ms = completed_instant
                            .saturating_duration_since(turn.started_at)
                            .as_millis() as u64;
                        let ttft = turn.first_output_at.map(|t| {
                            t.saturating_duration_since(turn.started_at).as_millis() as u64
                        });
                        // WO-152: Use `StreamGenerationMeter` active streaming duration (strictly
                        // excluding tool execution, permission wait, and inter-request TTFT) instead
                        // of whole-turn `completed_instant - first_output_at`.
                        let window = turn.stream_meter.take_window(completed_instant);
                        let valid_window = (window.duration_ms > 0).then_some(window);
                        (ttft, valid_window, Some(total_ms))
                    } else {
                        (None, None, None)
                    };
                let host_stream_duration_ms = host_stream_window.map(|w| w.duration_ms);
                // R-007 final: synchronously commit THIS turn's deterministic ACP tokens, cost
                // (priced under THIS turn's model), TTFT, and duration to SQLite before scheduling
                // background native transcript/DB enrichment, so no completed turn is ever lost or
                // summed across models if superseded by a subsequent SelectThread/UsageContext.
                let committed_usage = apply_agy_acp_turn_completion_with_window(
                    previous_usage,
                    active_model_id.as_deref(),
                    metrics.context_used_tokens,
                    metrics.context_window_tokens,
                    usage.as_ref(),
                    host_ttft_ms,
                    host_stream_window,
                    turn_duration_ms,
                    &self.price_catalog,
                );
                let final_usage_permille = committed_usage.context_usage_permille;
                if !committed_usage.is_empty() {
                    let _ = self
                        .db
                        .update_thread_usage_metrics(&local_tid, &committed_usage);
                    self.emit(CoreEvent::ThreadUsageUpdated {
                        thread_id: local_tid.clone(),
                        usage: committed_usage.clone(),
                    });
                    let delta_cost = committed_usage
                        .estimated_cost_micros
                        .unwrap_or(0)
                        .saturating_sub(prev_cost);
                    let delta_tokens = committed_usage
                        .total_tokens
                        .unwrap_or(0)
                        .saturating_sub(prev_tokens);
                    if delta_cost > 0 || delta_tokens > 0 {
                        self.record_turn_cost_into_quota_backcalc(
                            harness,
                            active_model_id.as_deref(),
                            delta_cost,
                            delta_tokens,
                            now,
                        );
                    }
                }
                let prompt_was_compact = finished_turn
                    .as_ref()
                    .is_some_and(|t| t.prompt_is_compact);
                let compact_context_tokens = committed_usage
                    .context_used_tokens
                    .or(metrics.context_used_tokens)
                    .filter(|&v| v > 0);
                let host_speed_already_recorded =
                    committed_usage.session_timed_output_ms.unwrap_or(0) > prev_timed_ms;
                let supports_agy_quota =
                    crate::harness::acp_profile::AcpHarnessProfile::for_harness(harness)
                        .is_some_and(|p| p.supports_agy_quota_banner);
                if is_agy_native {
                    let obs = AgyTurnObservation {
                        active_model_id,
                        acp_context_used: metrics.context_used_tokens,
                        acp_context_window: metrics.context_window_tokens,
                        prompt_usage: None,
                        host_ttft_ms,
                        host_stream_duration_ms: (!host_speed_already_recorded)
                            .then_some(host_stream_duration_ms)
                            .flatten(),
                        turn_duration_ms,
                        previous_usage: (!committed_usage.is_empty()).then_some(committed_usage),
                        is_turn_completion: false,
                    };
                    self.schedule_agy_usage_collect(&local_tid, obs, now);
                }
                if supports_agy_quota {
                    self.trigger_agy_quota_refresh(false);
                }

                let is_cancelled = stop_reason == "cancelled";
                let had_error = error.is_some();
                let normal_end = finished_turn.is_some() && stop_reason == "end_turn" && !had_error;
                if is_agy_native
                    && stop_reason == "end_turn"
                    && !had_error
                    && prompt_was_compact
                {
                    // WO-160 (T-19): Record manual `/compact` keyed by process-unique
                    // `client_instance_id` and bidirectionally paired with Agy DB step watermark.
                    let (pre_step, window_start_ms) = self
                        .context_runtime
                        .pending_agy_manual_compact_windows
                        .remove(&local_tid)
                        .unwrap_or((None, now));
                    let post_step = self
                        .agy_session_ids
                        .get(&local_tid)
                        .and_then(|sid| {
                            crate::harness::agy_usage::probe_agy_max_compaction_step(
                                self.agy_native_home.as_deref(),
                                sid,
                            )
                            .ok()
                            .flatten()
                        });
                    let instance_id = self
                        .agy_clients
                        .get(&local_tid)
                        .map(|c| c.client_instance_id().to_string())
                        .unwrap_or_else(|| "agy-detached".to_string());
                    let _ = self.db.record_agy_manual_compaction(
                        &local_tid,
                        &instance_id,
                        request_id,
                        pre_step,
                        post_step,
                        window_start_ms,
                        now,
                        now,
                    );
                }
                if stop_reason == "end_turn"
                    && !had_error
                    && finished_turn
                        .as_ref()
                        .is_some_and(|t| t.prompt_is_compact && !t.emitted_assistant_text)
                {
                    let notice_text = match compact_context_tokens {
                        Some(tokens) => format!(
                            "上下文压缩已完成（当前上下文约 {}）",
                            crate::model::format_compact_tokens(tokens)
                        ),
                        None => "上下文压缩已完成".to_string(),
                    };
                    self.persist_and_emit_notice(
                        &local_tid,
                        "agy-compact-done",
                        notice_text,
                        now,
                    );
                }
                let native_status = if is_agy_native {
                    self.agy_session_ids
                        .get(&local_tid)
                        .map(|sid| self.agy_native_reader.read_conversation_status(sid))
                        .unwrap_or(AgyNativeStatus::Unknown)
                } else {
                    AgyNativeStatus::Idle
                };
                let cleared_bg_pending_idle = is_agy_native
                    && self
                        .agy_background_trackers
                        .get_mut(&local_tid)
                        .is_some_and(AgyBackgroundTracker::take_pending_idle_confirm);
                if cleared_bg_pending_idle
                    && !is_cancelled
                    && !had_error
                    && native_status != AgyNativeStatus::Idle
                    && !self
                        .agy_background_trackers
                        .get(&local_tid)
                        .is_some_and(AgyBackgroundTracker::has_active_work)
                {
                    self.agy_wake_observers
                        .entry(local_tid.clone())
                        .or_default()
                        .observe_activity(Duration::ZERO, completed_instant);
                }
                let (bg_summary, has_active_bg_work) = if is_agy_native {
                    let bg_status = self.emit_agy_background_status(&local_tid, Some(native_status));
                    let active = self
                        .agy_background_trackers
                        .get(&local_tid)
                        .is_some_and(AgyBackgroundTracker::has_active_work)
                        || self
                            .agy_wake_observers
                            .get(&local_tid)
                            .is_some_and(AgyWakeObserver::is_observing);
                    (bg_status.summary, active)
                } else {
                    (String::new(), false)
                };

                if is_cancelled || had_error {
                    if let Some(observer) = self.agy_wake_observers.get_mut(&local_tid) {
                        observer.pending_completion = false;
                    }
                    self.agy_inflight_tools_by_wire_id.remove(&local_tid);
                    self.settle_running_tools_for_thread(&local_tid, now);
                } else if !has_active_bg_work && native_status == AgyNativeStatus::Idle {
                    if is_agy_native && self.has_queued_agy_events(&local_tid) {
                        // A late tool update may already follow PromptCompleted.
                        // Retry the Idle fallback once the driver drains the FIFO.
                        self.agy_wake_observers
                            .entry(local_tid.clone())
                            .or_default()
                            .set_last_native_status(native_status);
                    } else {
                        self.settle_idle_agy_tools(&local_tid, now);
                    }
                }

                let has_pending_interactions = self
                    .db
                    .get_thread_metadata(&local_tid, now)
                    .ok()
                    .flatten()
                    .is_some_and(|meta| meta.has_pending_interactions());
                let final_state = if has_pending_interactions {
                    ThreadRunState::NeedsAttention
                } else if is_cancelled || had_error {
                    ThreadRunState::Idle
                } else if has_active_bg_work {
                    ThreadRunState::Running {
                        action_summary: bg_summary,
                    }
                } else {
                    ThreadRunState::Completed
                };

                let updated = self.db.update_thread_state_and_metrics(
                    &local_tid,
                    &final_state,
                    &metrics,
                    now,
                );
                if matches!(updated, Ok(Some(_)))
                    && final_state == ThreadRunState::Completed
                    && stop_reason == "end_turn"
                    && let Some(turn) = finished_turn
                    && turn.in_flight_prompt_ids.is_empty()
                    && turn.emitted_assistant_text
                {
                    self.publish_prediction(&local_tid, turn.prediction);
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.turn.completed",
                    &serde_json::json!({
                        "request_id": request_id,
                        "stop_reason": stop_reason,
                        "had_error": had_error,
                        "background_listening": has_active_bg_work,
                    })
                    .to_string(),
                    now,
                );
                self.emit(CoreEvent::ThreadStateUpdated {
                    thread_id: local_tid.clone(),
                    state: final_state,
                    turn_metrics: metrics,
                });

                if let Some(mut err) = error {
                    err.message = clean_diagnostic(&err.message);
                    if initial_unknown_acceptance {
                        self.record_delegation_unknown_dispatch_for_child(
                            &local_tid,
                            &err.message,
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Interrupted,
                            Some(&err.message),
                            now,
                        );
                    } else {
                        self.evaluate_agy_turn_rate_limit(
                            &local_tid,
                            err.rpc_code,
                            &err.message,
                            now,
                        );
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Failed,
                            Some(&err.message),
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Failed,
                            Some(&err.message),
                            now,
                        );
                    }
                    self.persist_and_emit_notice(
                        &local_tid,
                        "agy-turn-failed",
                        format!("agy 回合失败：{}", err.message),
                        now,
                    );
                    self.emit(CoreEvent::Error {
                        operation: "AgyTurn".into(),
                        message: err.message,
                    });
                } else if is_cancelled {
                    self.record_delegation_terminal_for_child(
                        &local_tid,
                        DelegationPhase::Cancelled,
                        Some("agy 回合已取消"),
                        now,
                    );
                    self.on_target_thread_terminal(
                        &local_tid,
                        WatchTerminalOutcome::Cancelled,
                        Some("agy 回合已取消"),
                        now,
                    );
                } else if !has_active_bg_work && !has_pending_interactions {
                    let has_armed_watch = self.has_agy_target_watch(&local_tid);
                    let queued = self.has_queued_agy_events(&local_tid);
                    if !has_armed_watch || (native_status == AgyNativeStatus::Idle && !queued) {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Succeeded,
                            None,
                            now,
                        );
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Succeeded,
                            None,
                            now,
                        );
                    }
                    // A watch can also be registered while the queue drains or while
                    // an inflight foreground tool awaits native Idle confirmation.
                    if normal_end
                        && (queued
                            || (has_armed_watch && self.has_agy_target_watch(&local_tid))
                            || self.agy_inflight_tools_by_wire_id.contains_key(&local_tid))
                    {
                        self.agy_wake_observers
                            .entry(local_tid.clone())
                            .or_default()
                            .pending_completion = true;
                    }
                }
                if prompt_was_compact || self.is_long_session_auto_compacting(&local_tid) {
                    let compact_ok = stop_reason == "end_turn" && !had_error && !is_cancelled;
                    self.on_long_session_compaction_finished(&local_tid, compact_ok, now);
                }
                if !has_pending_interactions {
                    if !has_active_bg_work {
                        self.on_long_session_usage_updated(&local_tid, final_usage_permille, now);
                    }
                    self.drain_pending_watches_for_parent(&local_tid, now);
                    self.drain_thread_mailbox_on_idle(&local_tid, now);
                    if !has_active_bg_work && !self.active_agy_turns.contains_key(&local_tid) {
                        self.try_recycle_pending_agy_client_if_idle(&local_tid, now);
                    }
                }
                self.sample_and_emit_memory();
            }
            AgyEvent::TransportClosed {
                reason,
                recent_stderr,
            } => {
                self.handle_agy_disconnect(local_tid, reason, recent_stderr, now);
            }
        }
    }

    // Idle is only a native snapshot. A queued ACP frame can still carry
    // a tool failure, a permission request or a new background activity.
    pub(super) fn has_queued_agy_events(&self, id: &str) -> bool {
        self.agy_clients
            .get(id)
            .is_some_and(|client| !client.event_receiver().is_empty())
    }

    pub(super) fn has_agy_target_watch(&self, id: &str) -> bool {
        self.has_remote_watch_for_target(id) || has_armed_watch_for_target(&self.db, id)
    }

    pub(super) fn tick_agy_background_and_wake_observers(&mut self, now: i64) {
        if self.agy_clients.is_empty() {
            return;
        }
        let mut active_tids: Vec<String> = self
            .agy_clients
            .iter()
            .filter(|(_, client)| client.profile().supports_agy_background_observer)
            .map(|(tid, _)| tid.clone())
            .collect();
        if !active_tids.is_empty() {
            active_tids.sort();
            self.poll_agy_observers(active_tids, false, now);
        }
        if !self.agy_pending_recycle_threads.is_empty() {
            let mut pending_tids: Vec<String> = self
                .agy_pending_recycle_threads
                .keys()
                .cloned()
                .collect();
            pending_tids.sort();
            for tid in pending_tids {
                self.try_recycle_pending_agy_client_if_idle(&tid, now);
            }
        }
    }

    pub(super) fn poll_agy_observers(&mut self, active_tids: Vec<String>, force: bool, now: i64) {
        let poll_now = Instant::now();
        for local_tid in active_tids {
            let has_active_fg = self.active_agy_turns.contains_key(&local_tid);
            if !has_active_fg && self.has_queued_agy_events(&local_tid) {
                continue;
            }
            let Some(native_sid) = self.agy_session_ids.get(&local_tid).cloned() else {
                continue;
            };
            let has_local_bg = self
                .agy_background_trackers
                .get(&local_tid)
                .is_some_and(AgyBackgroundTracker::has_active_work);
            let is_observing = self
                .agy_wake_observers
                .get(&local_tid)
                .is_some_and(AgyWakeObserver::is_observing);
            let last_native = self
                .agy_wake_observers
                .get(&local_tid)
                .map(AgyWakeObserver::last_native_status);
            let retry_idle_tools = !has_active_fg
                && last_native == Some(AgyNativeStatus::Idle)
                && self.agy_inflight_tools_by_wire_id.contains_key(&local_tid);
            if !force
                && self
                    .agy_wake_observers
                    .get(&local_tid)
                    .is_some_and(|obs| !obs.should_poll(self.agy_wake_poll_interval, poll_now))
            {
                continue;
            }
            let has_armed_watch = self.has_agy_target_watch(&local_tid);
            if !has_local_bg
                && !is_observing
                && last_native != Some(AgyNativeStatus::Running)
                && !retry_idle_tools
                && !has_armed_watch
                && !self.thread_mailbox.has_ready_batch(&local_tid)
            {
                let observer = self
                    .agy_wake_observers
                    .entry(local_tid.clone())
                    .or_default();
                if !self.agy_inflight_tools_by_wire_id.contains_key(&local_tid) {
                    observer.pending_completion = false;
                }
                observer.mark_idle_poll(poll_now);
                if !has_active_fg {
                    self.try_recycle_pending_agy_client_if_idle(&local_tid, now);
                }
                continue;
            }

            let reader = Arc::clone(&self.agy_native_reader);
            let wake_window = self.agy_wake_expect_timeout;

            let mut tracker = self
                .agy_background_trackers
                .remove(&local_tid)
                .unwrap_or_default();
            let mut observer = self
                .agy_wake_observers
                .remove(&local_tid)
                .unwrap_or_default();
            let outcome = observer.poll(
                &native_sid,
                reader.as_ref(),
                &mut tracker,
                has_active_fg,
                wake_window,
                poll_now,
            );
            let remaining_bg_work = tracker.has_active_work() || observer.is_observing();
            self.agy_background_trackers
                .insert(local_tid.clone(), tracker);
            self.agy_wake_observers.insert(local_tid.clone(), observer);

            let mut had_meaningful_activity = !outcome.reconciled_tasks.is_empty();
            self.reconcile_agy_task_cards(&local_tid, outcome.reconciled_tasks, false, now);

            // 1. Stream incremental task log deltas to UI.
            for log_delta in outcome.task_log_deltas {
                had_meaningful_activity = true;
                self.emit(CoreEvent::ToolOutputDelta {
                    thread_id: local_tid.clone(),
                    item_id: log_delta.tool_item_id,
                    delta: log_delta.delta,
                });
            }

            // 2. Persist & emit settled subagents.
            for settled_sub in outcome.settled_subagents {
                had_meaningful_activity = true;
                let detail = if settled_sub.succeeded {
                    format!("子代理 {} 已执行完成（CASCADE_RUN_STATUS_IDLE）", settled_sub.subagent.subagent_id)
                } else {
                    format!("子代理 {} 已终止或归属核验异常已结清", settled_sub.subagent.subagent_id)
                };
                self.settle_agy_subagent_card(
                    &local_tid,
                    &settled_sub.subagent,
                    settled_sub.succeeded,
                    detail,
                    now,
                );
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.subagent.settled",
                    &serde_json::json!({
                        "subagent_id": settled_sub.subagent.subagent_id,
                        "succeeded": settled_sub.succeeded,
                    })
                    .to_string(),
                    now,
                );
            }

            // 3. Persist & emit settled detached background tasks (tool card + idempotent notice).
            for settled_task in outcome.settled_tasks {
                had_meaningful_activity = true;
                let settlement = settled_task.settlement;
                let tool_status = match settlement.kind {
                    BackgroundTaskSettlementKind::Cancelled => ToolStatus::Failed,
                    BackgroundTaskSettlementKind::Finished => {
                        if settlement.exit_code.is_some_and(|code| code != 0) {
                            ToolStatus::Failed
                        } else {
                            ToolStatus::Succeeded
                        }
                    }
                };
                if let Some(tracked) = settled_task.tracked {
                    let final_output = if tracked.accumulated_output.trim().is_empty() {
                        settlement.result_text.clone()
                    } else if !settlement.result_text.trim().is_empty()
                        && !tracked.accumulated_output.contains(settlement.result_text.trim())
                    {
                        format!("{}\n{}", tracked.accumulated_output, settlement.result_text)
                    } else {
                        tracked.accumulated_output.clone()
                    };
                    self.settle_agy_detached_task_card(
                        &local_tid,
                        &tracked,
                        tool_status,
                        settlement.exit_code.or(Some(if tool_status.is_succeeded() { 0 } else { 1 })),
                        final_output,
                        now,
                    );
                }

                let notice_id = background_settlement_item_id(
                    &native_sid,
                    &settlement.task_number,
                    settlement.step_index,
                );
                let summary_text = match settlement.kind {
                    BackgroundTaskSettlementKind::Finished => {
                        if let Some(code) = settlement.exit_code {
                            format!(
                                "后台任务 {} 已结清（finished，exit_code={}）",
                                settlement.task_id, code
                            )
                        } else {
                            format!("后台任务 {} 已结清（finished）", settlement.task_id)
                        }
                    }
                    BackgroundTaskSettlementKind::Cancelled => {
                        format!("后台任务 {} 已取消（cancelled）", settlement.task_id)
                    }
                };
                let ts = crate::store::format_transcript_timestamp_label(now, now);
                let notice = TranscriptItem::system_notice(notice_id, summary_text, ts);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &notice, now)
                {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.background_task.settled",
                    &serde_json::json!({
                        "task_id": settlement.task_id,
                        "step_index": settlement.step_index,
                        "kind": settlement.kind.as_str(),
                        "exit_code": settlement.exit_code,
                    })
                    .to_string(),
                    now,
                );
            }

            // 4. Persist & emit autonomous wake replies idempotently via deterministic item IDs.
            // Snapshot all already-persisted assistant messages in the current turn ONCE before
            // the loop (`WO-201` / `WO-193` R-1 P2) so:
            // - Any wake reply matching an earlier streamed assistant message in this turn is
            //   skipped even when a newer assistant message followed it;
            // - Two distinct new wake-reply steps in the same poll batch with identical short
            //   text do not swallow each other unless that text was already persisted.
            let persisted_turn_assistants: Vec<String> = if outcome.wake_replies.is_empty() {
                Vec::new()
            } else {
                self.db
                    .current_turn_assistant_message_contents(&local_tid)
                    .unwrap_or_default()
            };
            for reply in outcome.wake_replies {
                let body = sanitize_complete(&reply.content, None).visible_text;
                if is_duplicate_wake_reply_in_turn(&persisted_turn_assistants, &body) {
                    continue;
                }
                had_meaningful_activity = true;
                if let Some(thought) = reply
                    .thinking
                    .as_deref()
                    .map(|s| sanitize_complete(s, None).visible_text)
                    .filter(|s| !s.trim().is_empty())
                {
                    let thought_id = wake_thought_item_id(&native_sid, reply.step_index);
                    let rec = ToolCallRecord {
                        id: thought_id,
                        category: ToolCategory::Agent,
                        tool_name: "reasoning".to_string(),
                        summary: "agy 自主唤醒思考".to_string(),
                        status: ToolStatus::Succeeded,
                        line_count: Some(thought.lines().count()),
                        duration_ms: None,
                        payload: ToolPayload::Text {
                            detail: thought,
                        },
                        expanded: false,
                    };
                    let item = TranscriptItem::tool_call(rec);
                    if let Ok((seq_item, blob_meta)) =
                        self.db.upsert_transcript_item(&local_tid, &item, now)
                    {
                        if let Some(meta) = blob_meta {
                            self.emit(CoreEvent::PayloadBlobStored { meta });
                        }
                        self.emit(CoreEvent::TranscriptItemUpserted {
                            thread_id: local_tid.clone(),
                            item: seq_item,
                        });
                    }
                }
                let reply_id = wake_reply_item_id(&native_sid, reply.step_index);
                let ts = crate::store::format_transcript_timestamp_label(now, now);
                if body.trim().is_empty() {
                    continue;
                }
                let msg = TranscriptItem::assistant(reply_id, body, ts, false);
                if let Ok((seq_item, _)) = self.db.upsert_transcript_item(&local_tid, &msg, now) {
                    self.emit(CoreEvent::TranscriptItemUpserted {
                        thread_id: local_tid.clone(),
                        item: seq_item,
                    });
                }
                let _ = self.db.append_journal_event(
                    Some(&local_tid),
                    "agy.wake.reply_synced",
                    &serde_json::json!({
                        "step_index": reply.step_index,
                        "native_session_id": native_sid,
                    })
                    .to_string(),
                    now,
                );
            }

            if had_meaningful_activity {
                self.touch_agy_activity(&local_tid);
            }

            let bg_status = self.emit_agy_background_status(&local_tid, Some(outcome.native_status));

            // 5. Recheck after native I/O before publishing completion.
            if !has_active_fg
                && !self.has_queued_agy_events(&local_tid)
                && let Ok(Some(meta)) = self.db.get_thread_metadata(&local_tid, now)
                && !meta.has_pending_interactions()
            {
                if remaining_bg_work {
                    let listening_state = ThreadRunState::Running {
                        action_summary: bg_status.summary,
                    };
                    if meta.state != listening_state {
                        let _ = self.db.update_thread_state_and_metrics(
                            &local_tid,
                            &listening_state,
                            &meta.turn_metrics,
                            now,
                        );
                        self.emit(CoreEvent::ThreadStateUpdated {
                            thread_id: local_tid.clone(),
                            state: listening_state,
                            turn_metrics: meta.turn_metrics,
                        });
                    }
                } else if outcome.native_status == AgyNativeStatus::Idle {
                    if self.has_queued_agy_events(&local_tid) {
                        continue;
                    }
                    // A late ACP tool can replace the listening summary before
                    // the same poll settles the last task.
                    let completed_listener = meta.state.is_running()
                        && (has_local_bg
                            || is_observing
                            || meta
                                .state
                                .running_summary()
                                .is_some_and(|s| s.starts_with("后台监听中")));
                    if completed_listener {
                        let completed = ThreadRunState::Completed;
                        let _ = self.db.update_thread_state_and_metrics(
                            &local_tid,
                            &completed,
                            &meta.turn_metrics,
                            now,
                        );
                        // Publish the transition before delegation hydration
                        // overwrites the desktop's previous Running state.
                        self.emit(CoreEvent::ThreadStateUpdated {
                            thread_id: local_tid.clone(),
                            state: completed,
                            turn_metrics: meta.turn_metrics,
                        });
                        self.touch_agy_activity(&local_tid);
                    }
                    self.settle_idle_agy_tools(&local_tid, now);
                    if completed_listener || has_armed_watch {
                        self.record_delegation_terminal_for_child(
                            &local_tid,
                            DelegationPhase::Succeeded,
                            None,
                            now,
                        );
                    }
                    if has_armed_watch {
                        self.on_target_thread_terminal(
                            &local_tid,
                            WatchTerminalOutcome::Succeeded,
                            None,
                            now,
                        );
                    }
                    if (!has_armed_watch || !self.has_agy_target_watch(&local_tid))
                        && !self.agy_inflight_tools_by_wire_id.contains_key(&local_tid)
                        && let Some(observer) = self.agy_wake_observers.get_mut(&local_tid)
                    {
                        observer.pending_completion = false;
                    }
                    self.drain_pending_watches_for_parent(&local_tid, now);
                    self.drain_thread_mailbox_on_idle(&local_tid, now);
                    self.try_recycle_pending_agy_client_if_idle(&local_tid, now);
                }
            }
        }
    }

    /// Best-effort cancels in-flight agy turns, sends ACP `session/close` when supported,
    /// and tears down the per-session `AgyClient` process tree upon archive (`WO-007`).
    pub(super) fn best_effort_agy_archive_thread(&mut self, local_tid: &str, now: i64) -> bool {
        self.flush_agy_thought_block(local_tid, now);
        self.flush_agy_text_block(local_tid, now);
        let active_turn = self.active_agy_turns.remove(local_tid);
        self.clear_pending_remote_acp_steer_replies(local_tid);
        self.clear_child_turn_activity(local_tid);
        if let Some(ref stopped) = active_turn {
            let aborted = self
                .agy_aborted_prompt_ids
                .entry(local_tid.to_string())
                .or_default();
            aborted.extend(stopped.in_flight_prompt_ids.iter().copied());
        }
        if let Some(q) = self.agy_lifecycles.get_mut(local_tid) {
            let _ = q.remove_queued_prompts(|p| p.thread.id == local_tid);
        }
        let pending_ids: Vec<String> = self
            .pending_agy_interactions
            .iter()
            .filter(|(_, p)| p.local_thread_id == local_tid)
            .map(|(iid, _)| iid.clone())
            .collect();
        for iid in pending_ids {
            if let Some(pending) = self.pending_agy_interactions.remove(&iid)
                && let Some(client) = self.agy_clients.get(local_tid)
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
        if active_turn.is_some() {
            self.settle_running_tools_for_thread(local_tid, now);
        }

        let native_sid = self.agy_session_ids.remove(local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_config_options.remove(local_tid);
        self.agy_available_models.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_current_modes.remove(local_tid);
        self.agy_pending_mode_restore.remove(local_tid);
        self.agy_pending_recycle_threads.remove(local_tid);
        self.agy_lifecycles.remove(local_tid);

        let mut synced_native = false;
        if let Some(mut client) = self.agy_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_server_requests();
            if let Some(ref sid) = native_sid {
                if active_turn.is_some() {
                    let _ = client.session_cancel(sid);
                }
                if client.session_close(sid).is_ok() {
                    synced_native = true;
                }
            }
            let _ = client.shutdown(Duration::from_secs(2));
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.thread.archived",
                &serde_json::json!({
                    "native_session_id": native_sid,
                    "session_close_synced": synced_native,
                    "process_torn_down": true,
                })
                .to_string(),
                now,
            );
            return true;
        }
        synced_native
    }

    /// Gracefully closes a single idle `agy` thread's subprocess and clears all in-memory
    /// per-thread `agy` runtime caches without altering SQLite persistence (`WO-029`).
    pub(super) fn shutdown_agy_session_for_thread(&mut self, local_tid: &str) {
        let harness = self
            .agy_clients
            .get(local_tid)
            .map(AgyClient::harness)
            .unwrap_or(HarnessKind::Agy);
        self.session_credentials
            .revoke_for_thread(local_tid, Some(harness));
        if let Some(rx) = self.agy_reclaim_done_rxs.remove(local_tid) {
            let _ = rx.recv_timeout(Duration::from_secs(4));
        }
        if let Some(handle) = self.agy_reclaim_workers.remove(local_tid) {
            let _ = handle.join();
        }
        let native_sid = self.agy_session_ids.remove(local_tid);
        self.active_agy_turns.remove(local_tid);
        self.clear_pending_remote_acp_steer_replies(local_tid);
        self.agy_aborted_prompt_ids.remove(local_tid);
        self.pending_agy_interactions
            .retain(|_, p| p.local_thread_id != local_tid);
        self.agy_background_trackers.remove(local_tid);
        self.agy_inflight_tools_by_wire_id.remove(local_tid);
        self.agy_wake_observers.remove(local_tid);
        self.agy_last_emitted_bg_status.remove(local_tid);
        self.agy_last_activity_at.remove(local_tid);
        self.agy_auto_reclaim_blocked_kinds.remove(local_tid);
        self.agy_config_options.remove(local_tid);
        self.agy_available_models.remove(local_tid);
        self.agy_prompt_image_support.remove(local_tid);
        self.agy_current_modes.remove(local_tid);
        self.agy_pending_recycle_threads.remove(local_tid);
        self.agy_lifecycles.remove(local_tid);

        if let Some(mut client) = self.agy_clients.remove(local_tid) {
            let _ = client.cancel_all_pending_server_requests();
            if let Some(ref sid) = native_sid {
                let _ = client.session_close(sid);
            }
            let _ = client.shutdown(Duration::from_secs(2));
        }
    }

    /// Gracefully closes a single `agy` thread's subprocess and invalidates in-flight native
    /// usage collection for seamless native session relay (`WO-126`) without affecting other
    /// `agy` threads.
    pub(super) fn shutdown_agy_session_for_relay(&mut self, local_tid: &str, now: i64) {
        let had_client = self.agy_clients.contains_key(local_tid);
        self.agy_pending_mode_restore.remove(local_tid);
        self.agy_usage_queued.remove(local_tid);
        let gen_entry = self
            .agy_usage_generations
            .entry(local_tid.to_string())
            .or_insert(0);
        *gen_entry = gen_entry.saturating_add(1);
        self.shutdown_agy_session_for_thread(local_tid);
        if had_client {
            let _ = self.db.append_journal_event(
                Some(local_tid),
                "agy.thread.seamless_relay_detached",
                &serde_json::json!({ "process_torn_down": true }).to_string(),
                now,
            );
        }
    }

    /// Handles [`UiCommand::EditAndRerunAgyMessage`] (`WO-029`):
    /// validates local idle `agy` state, clones & truncates the native `agy` SQLite DB
    /// (or resets to a fresh session when editing Turn 1), tears down the old `agy` process,
    /// truncates Workbench SQLite from `item_id` onwards, emits [`CoreEvent::ThreadTailPageLoaded`],
    /// and immediately submits `new_content` for rerun.
    pub(super) fn handle_edit_and_rerun_agy_message(
        &mut self,
        thread_id: String,
        item_id: String,
        new_content: String,
        now: i64,
    ) {
        const OP: &str = "EditAndRerunAgyMessage";
        let emit_err = |worker: &Self, message: String| {
            worker.emit(CoreEvent::Error {
                operation: OP.to_string(),
                message,
            });
        };

        let tid = thread_id.trim();
        let mid = item_id.trim();
        let trimmed_content = new_content.trim();
        if tid.is_empty() || mid.is_empty() {
            emit_err(self, "编辑重跑失败：缺少目标会话或消息 ID".to_string());
            return;
        }
        if trimmed_content.is_empty() {
            emit_err(self, "编辑后的消息内容不能为空".to_string());
            return;
        }

        let thread = match self.db.get_thread_metadata(tid, now) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                emit_err(self, format!("未找到会话：{tid}"));
                return;
            }
            Err(err) => {
                emit_err(self, format!("读取会话元数据失败：{err}"));
                return;
            }
        };

        if self
            .db
            .get_thread_archived_at_ms(tid)
            .ok()
            .flatten()
            .is_some()
        {
            emit_err(
                self,
                "已归档会话仅支持查看，请先取消归档再编辑重跑".to_string(),
            );
            return;
        }

        if thread.harness != HarnessKind::Agy {
            emit_err(
                self,
                format!(
                    "当前会话 Harness 为 {}，仅本地 agy 会话支持编辑回退并重跑",
                    thread.harness.label()
                ),
            );
            return;
        }

        let is_busy = matches!(
            thread.state,
            ThreadRunState::Running { .. } | ThreadRunState::NeedsAttention
        ) || thread.has_pending_interactions()
            || self.active_agy_turns.contains_key(tid)
            || self
                .pending_agy_interactions
                .values()
                .any(|p| p.local_thread_id == tid)
            || self
                .agy_lifecycles
                .get(tid)
                .is_some_and(|q| q.is_reclaiming() || q.queued_prompt_count() > 0)
            || self
                .agy_background_trackers
                .get(tid)
                .is_some_and(|t| t.active_task_count() > 0 || t.running_subagent_count() > 0);
        if is_busy {
            emit_err(
                self,
                "会话正在运行中，请先停止当前回合再编辑重跑".to_string(),
            );
            return;
        }

        let target = match self.db.resolve_agy_rollback_target(tid, mid) {
            Ok(Some(info)) => info,
            Ok(None) => {
                emit_err(
                    self,
                    "未在当前会话中找到可编辑的目标用户消息，未修改历史记录".to_string(),
                );
                return;
            }
            Err(err) => {
                emit_err(self, format!("解析目标用户消息失败：{err}"));
                return;
            }
        };

        if target.target_is_watch_wake {
            emit_err(self, "系统监听唤醒消息不支持编辑回退".to_string());
            return;
        }

        // Fail-closed native DB clone & truncation BEFORE tearing down the process or mutating SQLite.
        let conversations_dir = agy_conversations_dir(self.agy_native_home.as_deref());
        let old_native_sid = thread
            .native_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let next_native_sid: Option<String> = if target.keep_user_turns_before == 0 {
            None
        } else {
            let Some(ref source_sid) = old_native_sid else {
                emit_err(
                    self,
                    "当前 agy 会话缺少原生会话 ID，无法安全回退历史（未修改当前记录）"
                        .to_string(),
                );
                return;
            };
            match clone_and_truncate_agy_native_db(
                &conversations_dir,
                source_sid,
                target.keep_user_turns_before,
            ) {
                Ok(new_sid) => Some(new_sid),
                Err(err) => {
                    emit_err(
                        self,
                        format!(
                            "克隆并裁剪 agy 原生会话库失败（未修改当前记录）：{}",
                            clean_diagnostic(&err.message)
                        ),
                    );
                    return;
                }
            }
        };

        // Preserve thread's confirmed agy execution mode before tearing down the old process.
        // WO-026 DB-persisted `permission_mode` takes strict priority on reload; only stash
        // in-memory mode as a fallback when no persisted mode exists yet.
        let preserved_mode = if thread.permission_mode.is_none() {
            self.agy_current_modes.get(tid).cloned()
        } else {
            None
        };

        // Tear down old agy process and runtime maps so the rerun boots cleanly on the new session.
        self.shutdown_agy_session_for_thread(tid);

        if let Err(err) = self
            .db
            .truncate_thread_transcript_from_seq(tid, target.target_item_seq, now)
        {
            if let Some(ref derived_sid) = next_native_sid {
                remove_derived_agy_db(&conversations_dir, derived_sid);
            }
            emit_err(self, format!("截断本地会话记录失败：{err}"));
            return;
        }

        if let Err(err) = self
            .db
            .update_thread_native_session(tid, next_native_sid.as_deref(), now)
        {
            emit_err(self, format!("更新 agy 原生会话 ID 失败：{err}"));
            return;
        }
        self.emit(CoreEvent::NativeSessionUpdated {
            thread_id: tid.to_string(),
            native_session_id: next_native_sid.clone(),
        });

        let _ = self.db.append_journal_event(
            Some(tid),
            "agy.thread.rolled_back",
            &serde_json::json!({
                "target_item_id": mid,
                "target_item_seq": target.target_item_seq,
                "keep_user_turns_before": target.keep_user_turns_before,
                "old_native_session_id": old_native_sid,
                "new_native_session_id": next_native_sid,
            })
            .to_string(),
            now,
        );

        // Reload tail page and push to UI so truncated suffix disappears immediately.
        if let (Ok(Some(mut refreshed_thread)), Ok(tail_page)) = (
            self.db.get_thread_metadata(tid, now),
            self.db.load_transcript_tail_to_latest_user(
                tid,
                DEFAULT_TRANSCRIPT_PAGE_SIZE,
                MAX_INITIAL_USER_BACKFILL_ITEMS,
            ),
        ) {
            if let Ok(changes) = self.db.load_thread_turn_changes(tid) {
                refreshed_thread.turn_changes = changes;
            }
            self.emit(CoreEvent::ThreadTailPageLoaded {
                thread: refreshed_thread,
                tail_page,
            });
        }

        if let Some(mode_id) = preserved_mode {
            self.agy_pending_mode_restore
                .insert(tid.to_string(), mode_id);
        }

        // Immediately submit the edited prompt on the same thread, preserving model/thinking/mode.
        let origin = SubmitOrigin::User {
            draft_key: "__edit_rerun__".to_string(),
            draft_version: 0,
        };
        match self.db.submit_prompt_with_attachments(
            &thread.workspace_id,
            Some(tid),
            trimmed_content,
            HarnessKind::Agy,
            thread.model_id.as_deref(),
            thread.thinking_level,
            &origin,
            &[],
            &[],
            &[],
            now,
        ) {
            Ok((submitted_thread, user_item, created_new_thread)) => {
                let model_id = thread.model_id.clone();
                let thinking_level = thread.thinking_level;
                self.thread_mailbox
                    .resume_after_submission(tid, &origin, &user_item.item);
                self.emit(CoreEvent::PromptSubmitted {
                    thread: submitted_thread.clone(),
                    user_item,
                    created_new_thread,
                    origin,
                });
                self.enqueue_and_dispatch_prompt(
                    submitted_thread,
                    trimmed_content.to_string(),
                    model_id,
                    thinking_level,
                    now,
                );
            }
            Err(err) => {
                emit_err(self, format!("重新提交编辑后的提示词失败：{err}"));
            }
        }
    }
}
