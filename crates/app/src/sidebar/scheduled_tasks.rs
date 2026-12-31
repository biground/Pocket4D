//! Dedicated sidebar「定时任务」section, session-top failure/history banner, and task editor
//! modal (`WO-159`).
//!
//! Strict UX invariants:
//! - Normal/succeeded runs stay completely silent: zero unread dot, zero unread bolding, zero
//!   interrupting toast notifications; trailing slot shows only restrained next-run time
//!   (`下次 09:00` / `2h 后` / `已暂停`) at `>= 15px`.
//! - Failed runs render high-visibility error emphasis (vivid error accent bar + failure icon +
//!   explicit recent failure reason summary) in both the sidebar item and the session top banner.
//! - Every text element in this module strictly enforces the global `>= 15px` floor.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    AnyElement, Context, Entity, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    prelude::FluentBuilder as _, px, rgb, svg,
};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    HarnessKind, ModelOption, PeerConnectionStatus, ThreadRunState, ThinkingLevel, WorkbenchStore,
    WorkspaceProject, compact_single_line, display_harness_name,
};
use workbench_core::peer::RemoteThreadSummary;
use workbench_core::schedule::{
    CliShellKind, MAX_INTERVAL_MINUTES, MAX_SCHEDULE_FALLBACK_TARGETS, MIN_INTERVAL_MINUTES,
    OsSyncState, ScheduleSpec, ScheduleWeekday, ScheduledRunStatus, ScheduledTaskDraft,
    ScheduledTaskFallbackTarget, ScheduledTaskFallbackTrigger, ScheduledTaskRecord,
    ScheduledTaskRunRecord, civil_from_days, compute_upcoming_runs_at_ms,
    default_fallback_triggers, derive_scheduled_task_name_from_prompt, epoch_ms_to_local_parts,
    format_next_run_compact, format_schedule_spec_summary,
    format_scheduled_task_cli_command_with_tz, local_civil_to_epoch_ms,
    local_tz_offset_minutes_at, normalize_fallback_targets, normalize_fallback_triggers,
    validate_civil_date, validate_schedule_spec_for_save, weekday_from_days,
};
use workbench_core::store::unix_epoch_ms;
use workbench_core::theme::MIN_FONT_SIZE_DIP;

use crate::layout::WorkbenchShell;
use crate::sidebar::{
    SidebarHarnessIcon, SidebarHostFilter, format_short_host_tag, is_controllable_remote_host,
    is_remote_scheduled_task_thread, render_doing_glint, render_harness_icon,
    resolve_sidebar_host_filter,
};
use crate::theme::{DefaultApprovalMode, GpuiTheme, TurnOutcome};

/// Quick-pick common local times shown inside the inline time picker (`WO-224`).
pub const QUICK_SCHEDULE_TIMES: [&str; 8] = [
    "08:00", "09:00", "10:00", "12:00", "14:00", "18:00", "21:00", "22:00",
];

/// Quick-pick common 5-field cron presets (`WO-224`).
pub const QUICK_SCHEDULE_CRONS: [(&str, &str); 4] = [
    ("0 9 * * 1-5", "每个工作日 09:00"),
    ("0 */2 * * *", "每 2 小时整点"),
    ("30 18 * * 5", "每周五 18:30"),
    ("0 9 1 * *", "每月 1 日 09:00"),
];

/// Schedule repeat mode selected in the Codex-minimal scheduled-task create/edit modal (`WO-224`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScheduledTaskModalMode {
    #[default]
    Daily,
    Workdays,
    Weekly,
    Interval,
    Once,
    Cron,
}

impl ScheduledTaskModalMode {
    pub const ALL: [Self; 6] = [
        Self::Daily,
        Self::Workdays,
        Self::Weekly,
        Self::Interval,
        Self::Once,
        Self::Cron,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Workdays => "workdays",
            Self::Weekly => "weekly",
            Self::Interval => "interval",
            Self::Once => "once",
            Self::Cron => "cron",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Daily => "每天",
            Self::Workdays => "工作日",
            Self::Weekly => "每周",
            Self::Interval => "间隔",
            Self::Once => "单次",
            Self::Cron => "自定义 Cron",
        }
    }

    pub const fn subtitle(self) -> Option<&'static str> {
        match self {
            Self::Daily | Self::Weekly => None,
            Self::Workdays => Some("周一至周五"),
            Self::Interval => Some("按分钟、小时或天循环"),
            Self::Once => Some("仅在指定日期运行一次"),
            Self::Cron => Some("5 段标准表达式"),
        }
    }

    pub const fn uses_time_row(self) -> bool {
        matches!(
            self,
            Self::Daily | Self::Workdays | Self::Weekly | Self::Once
        )
    }

    pub fn from_spec(spec: &ScheduleSpec) -> Self {
        match spec {
            ScheduleSpec::Interval { .. } => Self::Interval,
            ScheduleSpec::Daily { .. } => Self::Daily,
            ScheduleSpec::Weekly { weekdays, .. } => {
                let unique: BTreeSet<ScheduleWeekday> = weekdays.iter().copied().collect();
                let workdays: BTreeSet<ScheduleWeekday> = [
                    ScheduleWeekday::Mon,
                    ScheduleWeekday::Tue,
                    ScheduleWeekday::Wed,
                    ScheduleWeekday::Thu,
                    ScheduleWeekday::Fri,
                ]
                .into_iter()
                .collect();
                if unique == workdays {
                    Self::Workdays
                } else {
                    Self::Weekly
                }
            }
            ScheduleSpec::Once { .. } => Self::Once,
            ScheduleSpec::Cron { .. } => Self::Cron,
        }
    }
}

/// Unit selected for [`ScheduledTaskModalMode::Interval`] (`WO-224`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScheduledIntervalUnit {
    Minutes,
    #[default]
    Hours,
    Days,
}

impl ScheduledIntervalUnit {
    pub const ALL: [Self; 3] = [Self::Minutes, Self::Hours, Self::Days];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Minutes => "minutes",
            Self::Hours => "hours",
            Self::Days => "days",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Minutes => "分钟",
            Self::Hours => "小时",
            Self::Days => "天",
        }
    }

    pub const fn factor_minutes(self) -> u32 {
        match self {
            Self::Minutes => 1,
            Self::Hours => 60,
            Self::Days => 1440,
        }
    }

    pub const fn from_total_minutes(every_minutes: u32) -> (u32, Self) {
        if every_minutes >= 1440 && every_minutes.is_multiple_of(1440) {
            (every_minutes / 1440, Self::Days)
        } else if every_minutes >= 60 && every_minutes.is_multiple_of(60) {
            (every_minutes / 60, Self::Hours)
        } else {
            (every_minutes, Self::Minutes)
        }
    }
}

/// Single-active inline expandable picker inside the scheduled-task modal (`WO-224`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledTaskModalPicker {
    Repeat,
    IntervalUnit,
    OnceQuick,
    CronQuick,
    Time,
    Workspace,
    Model,
    Thinking,
    Fallback,
    Permission,
}

/// Minimal inline confirmation sheet displayed over the scheduled-task modal (`WO-224`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledTaskConfirmKind {
    DiscardChanges,
    FullAutoPermission,
    RunOnce,
    DeleteTask,
}

/// Outcome returned when applying a [`CoreEvent::ScheduledTaskUpserted`] receipt (`WO-224`/`R-224`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledTaskUpsertOutcome {
    /// Receipt belongs to an external or unrelated task — ignore in the modal.
    IgnoredExternalReceipt,
    /// Task persisted and OS scheduler synced cleanly with no newer local edits — close the modal.
    CloseCleanly,
    /// Task persisted cleanly, but the user kept editing while save was in flight — stay open dirty.
    KeepOpenWithNewEdits,
    /// Task persisted locally (ID now locked) but OS sync failed or drifted — stay open.
    KeepOpenWithSyncError,
}

/// Immutable snapshot of all user-editable modal fields used for dirty detection and
/// save-in-flight submission isolation (`R-224` R224-02).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScheduledTaskModalDirtySnapshot {
    pub fingerprint: String,
}

static MODAL_SCHEDULE_TASK_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generates a deterministic-charset (`[a-z0-9-]`, <= 64 chars) task ID before dispatching a new
/// task upsert so the modal can match its own [`CoreEvent::ScheduledTaskUpserted`] receipt (`R-224`).
pub fn generate_modal_scheduled_task_id(now_ms: i64) -> String {
    let seq = MODAL_SCHEDULE_TASK_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let ts = now_ms.max(0) as u64;
    format!("sched-{ts:x}-{pid:x}-{seq}")
}

/// Formats the honest post-upsert success toast distinguishing `OsSyncState::Pending` (`R-224` R224-09).
pub fn format_upsert_success_toast(task: &ScheduledTaskRecord, was_editing: bool) -> &'static str {
    if task.os_sync_state == OsSyncState::Pending {
        "定时任务已保存（后台系统同步待确认）"
    } else if was_editing {
        if task.enabled {
            "已保存并同步系统调度"
        } else {
            "已保存更改（已暂停）"
        }
    } else if task.enabled {
        "定时任务已创建并启用"
    } else {
        "定时任务已保存为暂停"
    }
}

/// Pure responsive layout geometry computed from `(viewport_w, viewport_h)` (`WO-224`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScheduledTaskModalLayout {
    pub modal_w: f32,
    pub modal_max_h: f32,
    pub outer_pad_x: f32,
    pub outer_pad_y: f32,
    pub body_pad_x: f32,
    pub header_pad_top: f32,
    pub footer_pad_bottom: f32,
    pub prompt_min_h: f32,
    pub prompt_max_h: f32,
    pub picker_max_h: f32,
    pub compact_narrow: bool,
    pub compact_short: bool,
    pub footer_stacked: bool,
    pub font_size_px: f32,
    pub title_font_size_px: f32,
}

/// Computes deterministic responsive modal geometry for any viewport size (`WO-224`).
///
/// Guarantees:
/// - `modal_w = (viewport_w - 32.0).clamp(320.0, 504.0)`
/// - `modal_max_h = (viewport_h - 48.0).clamp(360.0, 760.0)`
/// - `compact_narrow` activates when `modal_w < 420.0` (narrow viewports `< 452px`)
/// - `footer_stacked` activates when `modal_w < 400.0` so edit-mode left/right controls never clip
/// - All text sizes strictly obey `>= MIN_FONT_SIZE_DIP (15.0px)`
pub fn compute_scheduled_task_modal_layout(
    viewport_w: f32,
    viewport_h: f32,
    ui_font_size_px: f32,
) -> ScheduledTaskModalLayout {
    let safe_vw = if viewport_w.is_finite() && viewport_w > 0.0 {
        viewport_w
    } else {
        1280.0
    };
    let safe_vh = if viewport_h.is_finite() && viewport_h > 0.0 {
        viewport_h
    } else {
        800.0
    };
    let modal_w = (safe_vw - 32.0).clamp(320.0, 504.0);
    let modal_max_h = (safe_vh - 48.0).clamp(360.0, 760.0);
    let compact_narrow = modal_w < 420.0;
    let compact_short = modal_max_h < 500.0;
    let footer_stacked = modal_w < 400.0;
    let outer_pad_x = if safe_vw < 420.0 { 12.0 } else { 16.0 };
    let outer_pad_y = if safe_vh < 560.0 { 12.0 } else { 24.0 };
    let body_pad_x = if compact_narrow { 16.0 } else { 24.0 };
    let header_pad_top = if compact_short { 14.0 } else { 20.0 };
    let footer_pad_bottom = if compact_short { 14.0 } else { 20.0 };
    let prompt_min_h = if compact_short { 76.0 } else { 102.0 };
    let prompt_max_h = if compact_short { 132.0 } else { 200.0 };
    let picker_max_h = (modal_max_h * 0.42).clamp(140.0, 250.0);
    let font_size_px = ui_font_size_px.max(MIN_FONT_SIZE_DIP);
    let title_font_size_px = (font_size_px + 1.0).max(16.0);

    ScheduledTaskModalLayout {
        modal_w,
        modal_max_h,
        outer_pad_x,
        outer_pad_y,
        body_pad_x,
        header_pad_top,
        footer_pad_bottom,
        prompt_min_h,
        prompt_max_h,
        picker_max_h,
        compact_narrow,
        compact_short,
        footer_stacked,
        font_size_px,
        title_font_size_px,
    }
}

/// Modal editor state owned by `WorkbenchShell` for creating or editing a scheduled task (`WO-224`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskModalState {
    pub editing_task_id: Option<String>,
    pub workspace_id: String,
    pub harness: HarnessKind,
    pub model_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
    /// Plan A: New tasks default to `Some(DefaultApprovalMode::AutoWorkspace)`.
    pub permission_mode: Option<DefaultApprovalMode>,
    /// Preserved verbatim `permission_mode` from an existing task record while untouched on edit.
    pub preserved_permission_raw: Option<String>,
    pub fallback_enabled: bool,
    pub fallback_models: Vec<ScheduledTaskFallbackTarget>,
    pub fallback_triggers: Vec<ScheduledTaskFallbackTrigger>,
    /// Optional expanded sub-picker for a fallback entry's model list (`Some(slot_index)`).
    pub fallback_model_picker_slot: Option<usize>,

    // Non-destructive schedule drafts preserved across repeat-mode switches
    pub schedule_mode: ScheduledTaskModalMode,
    pub time_draft: String,
    pub weekdays: BTreeSet<ScheduleWeekday>,
    pub interval_value_draft: String,
    pub interval_unit: ScheduledIntervalUnit,
    pub once_date_draft: String,
    pub cron_expr_draft: String,
    pub enabled: bool,

    // Progressive disclosure & transient UI state
    pub advanced_open: bool,
    pub peek_next_runs: bool,
    pub cli_preview_open: bool,
    pub cli_copied: bool,
    pub active_picker: Option<ScheduledTaskModalPicker>,
    pub confirm_sheet: Option<ScheduledTaskConfirmKind>,

    // Save / OS sync confirmation loop & dirty-form tracking (`R-224` R224-02)
    pub saving: bool,
    pub pending_save_task_id: Option<String>,
    pub pending_save_snapshot: Option<ScheduledTaskModalDirtySnapshot>,
    pub sync_error_summary: Option<String>,
    pub sync_error_detail: Option<String>,
    pub sync_detail_open: bool,
    pub baseline_snapshot: ScheduledTaskModalDirtySnapshot,
    pub feedback: Option<(bool, String)>,
}

fn default_weekdays_set() -> BTreeSet<ScheduleWeekday> {
    [
        ScheduleWeekday::Mon,
        ScheduleWeekday::Wed,
        ScheduleWeekday::Fri,
    ]
    .into_iter()
    .collect()
}

/// Formats `YYYY-MM-DD` for tomorrow in local timezone `tz_offset_minutes`.
pub fn format_tomorrow_local_date(now_ms: i64, tz_offset_minutes: i32) -> String {
    let (_, _, _, _, _, _, days) = epoch_ms_to_local_parts(now_ms, tz_offset_minutes);
    let (y, m, d) = civil_from_days(days + 1);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Parses a persisted or CLI `permission_mode` string into a [`DefaultApprovalMode`].
pub fn parse_scheduled_permission_mode(raw: &str) -> Option<DefaultApprovalMode> {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "auto_workspace" | "auto-workspace" | "accept-edits" | "codex-auto" => {
            Some(DefaultApprovalMode::AutoWorkspace)
        }
        "plan_only" | "plan-only" | "plan" | "read-only" => Some(DefaultApprovalMode::PlanOnly),
        "on_request" | "on-request" | "ask" | "default" | "codex-ask" => {
            Some(DefaultApprovalMode::OnRequest)
        }
        "dangerously_skip_permissions"
        | "dangerously-skip-permissions"
        | "full_auto_dangerous"
        | "full-auto-dangerous"
        | "full-auto"
        | "codex-full-access" => Some(DefaultApprovalMode::FullAutoDangerous),
        _ => DefaultApprovalMode::from_key(&trimmed),
    }
}

/// Maps a [`DefaultApprovalMode`] to the canonical wire string persisted for `harness`.
pub const fn scheduled_permission_wire_value(
    mode: DefaultApprovalMode,
    harness: HarnessKind,
) -> &'static str {
    match harness {
        HarnessKind::Codex => mode.codex_mode_id(),
        HarnessKind::Agy => mode.agy_mode_id(),
        HarnessKind::OpenCode => mode.opencode_mode_id(),
        HarnessKind::QwenCode => mode.qwen_mode_id(),
        HarnessKind::Kilo => mode.kilo_mode_id(),
        HarnessKind::Omp => mode.omp_mode_id(),
        HarnessKind::Cline => mode.cline_mode_id(),
        HarnessKind::Pi => mode.key(),
    }
}

/// Concise UI label for a permission choice inside the scheduled-task modal.
pub const fn scheduled_permission_label(mode: DefaultApprovalMode) -> &'static str {
    match mode {
        DefaultApprovalMode::AutoWorkspace => "工作区自动",
        DefaultApprovalMode::PlanOnly => "计划只读",
        DefaultApprovalMode::OnRequest => "按需审批",
        DefaultApprovalMode::FullAutoDangerous => "完全自动",
    }
}

/// Concise UI subtitle for a permission choice inside the scheduled-task modal.
pub const fn scheduled_permission_desc(mode: DefaultApprovalMode) -> &'static str {
    match mode {
        DefaultApprovalMode::AutoWorkspace => "无人值守默认，允许工作区内读写与常规命令",
        DefaultApprovalMode::PlanOnly => "仅读取与分析，不修改任何文件",
        DefaultApprovalMode::OnRequest => "无人值守遇到确认可能等待超时",
        DefaultApprovalMode::FullAutoDangerous => "高危：跳过全部确认，需二次确认",
    }
}

/// Ordered 4-option list presented in the scheduled-task permission selector.
pub const SCHEDULED_PERMISSION_OPTIONS: [DefaultApprovalMode; 4] = [
    DefaultApprovalMode::AutoWorkspace,
    DefaultApprovalMode::PlanOnly,
    DefaultApprovalMode::OnRequest,
    DefaultApprovalMode::FullAutoDangerous,
];

/// Extracts an optional concise auto-title (<= 24 chars) from the first non-empty line of `prompt`.
/// Returns `None` when `prompt` has no usable text so the UI can show `"自动命名"`.
pub fn extract_auto_task_name(prompt: &str) -> Option<String> {
    let first = prompt.lines().find_map(|line| {
        let trimmed = line.trim();
        let stripped = trimmed
            .trim_start_matches(['#', '>', '*', '-', '•'])
            .trim();
        let cleaned = if stripped.is_empty() { trimmed } else { stripped };
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        (!collapsed.is_empty()).then_some(collapsed)
    })?;
    let chars: Vec<char> = first.chars().collect();
    if chars.len() > 24 {
        Some(chars.into_iter().take(24).collect())
    } else {
        Some(first)
    }
}

/// Returns the default CLI shell syntax for the current operating system.
pub const fn default_cli_shell_kind() -> CliShellKind {
    if cfg!(windows) {
        CliShellKind::PowerShell
    } else {
        CliShellKind::Bash
    }
}

/// Normalizes full-width digits/colon and parses `HH:MM` (accepts `9:00`, `09:30`, `09：30`).
pub fn parse_and_normalize_hh_mm(raw: &str) -> Result<(u8, u8, String), String> {
    let normalized_chars: String = raw
        .trim()
        .chars()
        .map(|ch| match ch {
            '：' => ':',
            '０'..='９' => char::from_u32((ch as u32) - ('０' as u32) + ('0' as u32)).unwrap_or(ch),
            other => other,
        })
        .collect();
    let (h_str, m_str) = normalized_chars
        .split_once(':')
        .ok_or_else(|| "时间格式无效，请输入 00:00–23:59".to_string())?;
    let h_trim = h_str.trim();
    let m_trim = m_str.trim();
    if h_trim.is_empty()
        || h_trim.len() > 2
        || m_trim.len() != 2
        || !h_trim.bytes().all(|b| b.is_ascii_digit())
        || !m_trim.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("时间格式无效，请输入 00:00–23:59".into());
    }
    let hour = h_trim
        .parse::<u8>()
        .map_err(|_| "时间格式无效，请输入 00:00–23:59".to_string())?;
    let minute = m_trim
        .parse::<u8>()
        .map_err(|_| "时间格式无效，请输入 00:00–23:59".to_string())?;
    if hour > 23 || minute > 59 {
        return Err(format!("时间超出范围：{hour:02}:{minute:02}"));
    }
    Ok((hour, minute, format!("{hour:02}:{minute:02}")))
}

/// Strictly parses a `YYYY-MM-DD` local calendar date, rejecting impossible dates like `2027-02-29`.
pub fn parse_strict_local_date(raw: &str) -> Result<(i32, u32, u32), String> {
    let normalized: String = raw
        .trim()
        .chars()
        .map(|ch| match ch {
            '－' | '—' | '/' => '-',
            '０'..='９' => char::from_u32((ch as u32) - ('０' as u32) + ('0' as u32)).unwrap_or(ch),
            other => other,
        })
        .collect();
    let segs: Vec<&str> = normalized.split('-').collect();
    if segs.len() != 3 || segs[0].len() != 4 || segs[1].is_empty() || segs[2].is_empty() {
        return Err("日期格式应为 YYYY-MM-DD".into());
    }
    if !segs
        .iter()
        .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("日期格式应为 YYYY-MM-DD".into());
    }
    let year = segs[0]
        .parse::<i32>()
        .map_err(|_| "年份格式无效".to_string())?;
    let month = segs[1]
        .parse::<u32>()
        .map_err(|_| "月份格式无效".to_string())?;
    let day = segs[2]
        .parse::<u32>()
        .map_err(|_| "日期格式无效".to_string())?;
    validate_civil_date(year, month, day)?;
    Ok((year, month, day))
}

/// Formats a timezone label matching the Codex minimal time trigger (e.g. `中国时间` / `UTC+08:00`).
pub fn format_tz_display_label(tz_offset_minutes: i32) -> String {
    if tz_offset_minutes == 8 * 60 {
        "中国时间".to_string()
    } else {
        let sign = if tz_offset_minutes >= 0 { '+' } else { '-' };
        let abs = tz_offset_minutes.abs();
        format!("UTC{sign}{:02}:{:02}", abs / 60, abs % 60)
    }
}

/// Formats an upcoming run timestamp relative to `now_ms` (`今天 09:00` / `明天 09:00` / `12月29日 周二 09:00`).
pub fn format_relative_run_time(run_ms: i64, now_ms: i64, tz_offset_minutes: i32) -> String {
    let (ny, _, _, _, _, _, now_days) = epoch_ms_to_local_parts(now_ms, tz_offset_minutes);
    let (ry, rm, rd, rh, rmin, _, run_days) = epoch_ms_to_local_parts(run_ms, tz_offset_minutes);
    let diff = run_days - now_days;
    match diff {
        0 => format!("今天 {rh:02}:{rmin:02}"),
        1 => format!("明天 {rh:02}:{rmin:02}"),
        2 => format!("后天 {rh:02}:{rmin:02}"),
        _ if ry == ny => {
            let wd = weekday_from_days(run_days).zh_short();
            format!("{rm}月{rd}日 {wd} {rh:02}:{rmin:02}")
        }
        _ => format!("{ry}年{rm}月{rd}日 {rh:02}:{rmin:02}"),
    }
}

/// Redacts obvious bearer tokens / API keys / secrets before presenting OS sync diagnostics.
pub fn sanitize_sync_error_text(raw: &str) -> String {
    let collapsed = raw
        .replace(['\r', '\n', '\t'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut sanitized = Vec::new();
    let mut redact_next = false;
    for token in collapsed.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let stripped = lower.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';' | ':'));
        if redact_next {
            let suffix = token
                .chars()
                .rev()
                .take_while(|c| matches!(c, ')' | ']' | ',' | ';'))
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            sanitized.push(format!("[REDACTED]{suffix}"));
            redact_next = false;
            continue;
        }
        if stripped == "bearer" || stripped == "--token" {
            sanitized.push(token.to_string());
            redact_next = true;
            continue;
        }
        if let Some((k, _)) = token.split_once('=') {
            let kl = k.to_ascii_lowercase();
            if kl.contains("token")
                || kl.contains("secret")
                || kl.contains("password")
                || kl.contains("apikey")
                || kl.contains("api_key")
            {
                sanitized.push(format!("{k}=[REDACTED]"));
                continue;
            }
        }
        sanitized.push(token.to_string());
    }
    sanitized.join(" ")
}

/// Builds a concise single-line sanitized OS sync failure headline.
pub fn summarize_os_sync_error(state: OsSyncState, raw_error: Option<&str>) -> String {
    let cleaned = raw_error
        .map(sanitize_sync_error_text)
        .filter(|s| !s.is_empty());
    match state {
        OsSyncState::Drift => "已保存至本地，检测到系统计划任务偏移".to_string(),
        _ => {
            if let Some(ref err) = cleaned {
                let lower = err.to_ascii_lowercase();
                if lower.contains("access is denied")
                    || lower.contains("0x80070005")
                    || lower.contains("permission denied")
                    || err.contains("拒绝访问")
                {
                    return "已保存至本地，系统调度同步失败（拒绝访问）".to_string();
                }
                if lower.contains("not found")
                    || lower.contains("enoent")
                    || err.contains("找不到")
                {
                    return "已保存至本地，系统调度器命令不可用".to_string();
                }
                return format!(
                    "已保存至本地，系统同步失败（{}）",
                    compact_single_line(err, 48)
                );
            }
            "已保存至本地，系统调度同步失败".to_string()
        }
    }
}

/// Live schedule validation & preview projection rendered on the quiet status line (`WO-224`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleModalEvaluation {
    pub spec: Result<ScheduleSpec, String>,
    pub upcoming_runs: Vec<i64>,
    pub summary: String,
    pub status_line: String,
    pub peek_line: Option<String>,
    pub can_peek: bool,
}

impl ScheduledTaskModalState {
    /// Creates the default Codex-minimal modal state for a brand-new task (Plan A: `AutoWorkspace`).
    pub fn new_default(
        workspace_id: String,
        harness: HarnessKind,
        model_id: Option<String>,
        thinking_level: Option<ThinkingLevel>,
        now_ms: i64,
        tz_offset_minutes: i32,
    ) -> Self {
        let mut state = Self {
            editing_task_id: None,
            workspace_id,
            harness,
            model_id: model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            thinking_level,
            permission_mode: Some(DefaultApprovalMode::AutoWorkspace),
            preserved_permission_raw: None,
            fallback_enabled: false,
            fallback_models: Vec::new(),
            fallback_triggers: default_fallback_triggers(),
            fallback_model_picker_slot: None,
            schedule_mode: ScheduledTaskModalMode::Daily,
            time_draft: "09:00".to_string(),
            weekdays: default_weekdays_set(),
            interval_value_draft: "2".to_string(),
            interval_unit: ScheduledIntervalUnit::Hours,
            once_date_draft: format_tomorrow_local_date(now_ms, tz_offset_minutes),
            cron_expr_draft: "0 9 * * 1-5".to_string(),
            enabled: true,
            advanced_open: false,
            peek_next_runs: false,
            cli_preview_open: false,
            cli_copied: false,
            active_picker: None,
            confirm_sheet: None,
            saving: false,
            pending_save_task_id: None,
            pending_save_snapshot: None,
            sync_error_summary: None,
            sync_error_detail: None,
            sync_detail_open: false,
            baseline_snapshot: ScheduledTaskModalDirtySnapshot::default(),
            feedback: None,
        };
        state.baseline_snapshot = state.dirty_snapshot("", "");
        state
    }

    /// Hydrates edit-mode state losslessly from a persisted [`ScheduledTaskRecord`], preserving
    /// `model_id`, `thinking_level`, `permission_mode`, `fallback_models`, and `fallback_triggers`.
    pub fn from_record(
        task: &ScheduledTaskRecord,
        now_ms: i64,
        tz_offset_minutes: i32,
    ) -> Self {
        let mode = ScheduledTaskModalMode::from_spec(&task.spec);
        let mut weekdays = default_weekdays_set();
        let mut time_draft = "09:00".to_string();
        let mut interval_value_draft = "2".to_string();
        let mut interval_unit = ScheduledIntervalUnit::Hours;
        let mut once_date_draft = format_tomorrow_local_date(now_ms, tz_offset_minutes);
        let mut cron_expr_draft = "0 9 * * 1-5".to_string();

        match &task.spec {
            ScheduleSpec::Daily { hour, minute } => {
                time_draft = format!("{hour:02}:{minute:02}");
            }
            ScheduleSpec::Weekly {
                weekdays: days,
                hour,
                minute,
            } => {
                time_draft = format!("{hour:02}:{minute:02}");
                if !days.is_empty() {
                    weekdays = days.iter().copied().collect();
                }
            }
            ScheduleSpec::Interval { every_minutes } => {
                let (val, unit) = ScheduledIntervalUnit::from_total_minutes(*every_minutes);
                interval_value_draft = val.to_string();
                interval_unit = unit;
            }
            ScheduleSpec::Once { run_at_ms } => {
                let (y, m, d, hh, mm, _, _) =
                    epoch_ms_to_local_parts(*run_at_ms, tz_offset_minutes);
                once_date_draft = format!("{y:04}-{m:02}-{d:02}");
                time_draft = format!("{hh:02}:{mm:02}");
            }
            ScheduleSpec::Cron { expr } => {
                cron_expr_draft = expr.clone();
            }
        }

        let preserved_permission_raw = task
            .permission_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let permission_mode = preserved_permission_raw
            .as_deref()
            .and_then(parse_scheduled_permission_mode);
        let fallback_enabled = !task.fallback_models.is_empty();
        let fallback_models = task.fallback_models.clone();
        let fallback_triggers = normalize_fallback_triggers(&task.fallback_triggers);

        let (sync_error_summary, sync_error_detail) =
            if matches!(task.os_sync_state, OsSyncState::Error | OsSyncState::Drift) {
                let summary =
                    summarize_os_sync_error(task.os_sync_state, task.os_sync_error.as_deref());
                let detail = task
                    .os_sync_error
                    .as_deref()
                    .map(sanitize_sync_error_text)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| task.os_sync_state.label_zh().to_string());
                (Some(summary), Some(detail))
            } else {
                (None, None)
            };

        let mut state = Self {
            editing_task_id: Some(task.id.clone()),
            workspace_id: task.workspace_id.clone(),
            harness: task.harness,
            model_id: task.model_id.clone(),
            thinking_level: task.thinking_level,
            permission_mode,
            preserved_permission_raw,
            fallback_enabled,
            fallback_models,
            fallback_triggers,
            fallback_model_picker_slot: None,
            schedule_mode: mode,
            time_draft,
            weekdays,
            interval_value_draft,
            interval_unit,
            once_date_draft,
            cron_expr_draft,
            enabled: task.enabled,
            advanced_open: false,
            peek_next_runs: false,
            cli_preview_open: false,
            cli_copied: false,
            active_picker: None,
            confirm_sheet: None,
            saving: false,
            pending_save_task_id: None,
            pending_save_snapshot: None,
            sync_error_summary,
            sync_error_detail,
            sync_detail_open: false,
            baseline_snapshot: ScheduledTaskModalDirtySnapshot::default(),
            feedback: None,
        };
        state.baseline_snapshot = state.dirty_snapshot(&task.prompt, &task.name);
        state
    }

    /// Returns `true` only when no save is in flight and no inline confirm sheet is blocking (`R-224` R224-01).
    pub const fn can_initiate_save(&self) -> bool {
        !self.saving && self.confirm_sheet.is_none()
    }

    /// Returns `true` strictly when the modal is awaiting a receipt for `task_id` (`R-224` R224-02).
    pub fn matches_pending_save_receipt(&self, task_id: &str) -> bool {
        self.saving && self.pending_save_task_id.as_deref() == Some(task_id)
    }

    /// Captures an immutable snapshot of all user-editable form fields (excluding identity metadata
    /// `editing_task_id` so creating a task and receiving its assigned ID stays clean unless the
    /// user actually modified form fields during save).
    pub fn dirty_snapshot(
        &self,
        prompt: &str,
        custom_name: &str,
    ) -> ScheduledTaskModalDirtySnapshot {
        let wds: Vec<&str> = self.weekdays.iter().map(|d| d.code()).collect();
        let fbs: Vec<String> = self
            .fallback_models
            .iter()
            .map(ScheduledTaskFallbackTarget::to_cli_spec)
            .collect();
        let trigs: Vec<&str> = self.fallback_triggers.iter().map(|t| t.code()).collect();
        ScheduledTaskModalDirtySnapshot {
            fingerprint: format!(
                "{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                prompt,
                custom_name,
                self.workspace_id,
                self.harness,
                self.model_id,
                self.thinking_level,
                self.effective_permission_mode(),
                self.fallback_enabled,
                fbs.join(";"),
                trigs.join(","),
                self.schedule_mode.code(),
                self.time_draft,
                wds.join(","),
                self.interval_value_draft,
                self.interval_unit.code(),
                self.once_date_draft,
                self.cron_expr_draft,
                self.enabled,
            ),
        }
    }

    pub fn is_dirty(&self, prompt: &str, custom_name: &str) -> bool {
        self.dirty_snapshot(prompt, custom_name) != self.baseline_snapshot
    }

    #[cfg(test)]
    pub fn mark_clean(&mut self, prompt: &str, custom_name: &str) {
        self.baseline_snapshot = self.dirty_snapshot(prompt, custom_name);
    }

    /// Resolves the persisted `permission_mode` value, preserving untouched raw strings on edit.
    pub fn effective_permission_mode(&self) -> Option<String> {
        if let Some(ref raw) = self.preserved_permission_raw
            && !raw.trim().is_empty()
        {
            return Some(raw.clone());
        }
        self.permission_mode
            .map(|mode| scheduled_permission_wire_value(mode, self.harness).to_string())
    }

    /// Human-readable permission label shown in the `权限模式` row.
    pub fn permission_display_label(&self) -> String {
        if let Some(mode) = self.permission_mode {
            scheduled_permission_label(mode).to_string()
        } else if let Some(ref raw) = self.preserved_permission_raw {
            raw.clone()
        } else {
            "默认（未指定）".to_string()
        }
    }

    /// Switches repeat mode non-destructively while retaining every other mode's draft values.
    pub fn switch_mode(&mut self, mode: ScheduledTaskModalMode) {
        self.schedule_mode = mode;
        self.active_picker = None;
        self.feedback = None;
    }

    /// Selects a new engine + optional explicit model ID, clamping `thinking_level` against
    /// `allowed_thinking` when an explicit thinking level was selected.
    pub fn select_model(
        &mut self,
        harness: HarnessKind,
        model_id: Option<String>,
        allowed_thinking: &[ThinkingLevel],
    ) {
        let harness_changed = self.harness != harness;
        self.harness = harness;
        self.model_id = model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(current_thinking) = self.thinking_level {
            self.thinking_level = Some(current_thinking.clamped_to(harness, allowed_thinking));
        }
        if harness_changed && self.permission_mode.is_some() {
            // Re-map preset permission onto the newly selected engine while keeping the user's tier.
            self.preserved_permission_raw = None;
        }
        self.feedback = None;
    }

    /// Explicitly chooses a permission tier (clearing any preserved raw override).
    pub fn set_permission_mode(&mut self, mode: DefaultApprovalMode) {
        self.permission_mode = Some(mode);
        self.preserved_permission_raw = None;
        self.feedback = None;
    }

    /// Toggles the fallback chain switch; populates a sensible non-primary default backup when enabled.
    pub fn toggle_fallback_enabled(&mut self, store: &WorkbenchStore) {
        self.fallback_enabled = !self.fallback_enabled;
        if self.fallback_enabled {
            if self.fallback_models.is_empty() {
                self.fallback_models
                    .push(default_fallback_candidate(self.harness, self.model_id.as_deref(), store, &[]));
            }
            if self.fallback_triggers.is_empty() {
                self.fallback_triggers = default_fallback_triggers();
            }
        } else {
            self.fallback_model_picker_slot = None;
        }
        self.feedback = None;
    }

    /// Adds a second fallback target up to [`MAX_SCHEDULE_FALLBACK_TARGETS`] (2).
    pub fn add_fallback_target(&mut self, store: &WorkbenchStore) {
        if self.fallback_models.len() >= MAX_SCHEDULE_FALLBACK_TARGETS {
            return;
        }
        self.fallback_enabled = true;
        let next = default_fallback_candidate(
            self.harness,
            self.model_id.as_deref(),
            store,
            &self.fallback_models,
        );
        self.fallback_models.push(next);
        self.feedback = None;
    }

    /// Removes fallback target at `idx` (retaining at least 1 entry while enabled; removing last disables).
    pub fn remove_fallback_target(&mut self, idx: usize) {
        if idx < self.fallback_models.len() {
            self.fallback_models.remove(idx);
        }
        if self.fallback_models.is_empty() {
            self.fallback_enabled = false;
        }
        self.fallback_model_picker_slot = None;
        self.feedback = None;
    }

    /// Updates fallback slot `idx` harness/model and clamps its thinking level against `allowed_thinking`.
    pub fn set_fallback_target_model(
        &mut self,
        idx: usize,
        harness: HarnessKind,
        model_id: Option<String>,
        allowed_thinking: &[ThinkingLevel],
    ) {
        let Some(target) = self.fallback_models.get_mut(idx) else {
            return;
        };
        target.harness = harness;
        target.model_id = model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(level) = target.thinking_level {
            target.thinking_level = Some(level.clamped_to(harness, allowed_thinking));
        }
        self.fallback_model_picker_slot = None;
        self.feedback = None;
    }

    /// Updates fallback slot `idx` thinking level.
    pub fn set_fallback_target_thinking(&mut self, idx: usize, thinking: Option<ThinkingLevel>) {
        if let Some(target) = self.fallback_models.get_mut(idx) {
            target.thinking_level = thinking;
            self.feedback = None;
        }
    }

    /// Toggles one fallback trigger condition (keeps at least 1 trigger active).
    pub fn toggle_fallback_trigger(&mut self, trigger: ScheduledTaskFallbackTrigger) {
        if let Some(pos) = self.fallback_triggers.iter().position(|t| *t == trigger) {
            if self.fallback_triggers.len() > 1 {
                self.fallback_triggers.remove(pos);
            }
        } else {
            self.fallback_triggers.push(trigger);
        }
        self.feedback = None;
    }

    /// Evaluates the current schedule fields against `now_ms` & `tz_offset_minutes` using Core's
    /// `validate_schedule_spec_for_save`, `compute_upcoming_runs_at_ms`, and `format_schedule_spec_summary`.
    pub fn evaluate_schedule(
        &self,
        now_ms: i64,
        tz_offset_minutes: i32,
    ) -> ScheduleModalEvaluation {
        let parsed = parse_modal_fields_to_spec(
            self.schedule_mode,
            &self.time_draft,
            &self.weekdays,
            &self.interval_value_draft,
            self.interval_unit,
            &self.once_date_draft,
            &self.cron_expr_draft,
            tz_offset_minutes,
        );
        let validated = parsed.and_then(|spec| {
            validate_schedule_spec_for_save(&spec, now_ms, tz_offset_minutes)
        });
        match validated {
            Ok(spec) => {
                let upcoming_runs =
                    compute_upcoming_runs_at_ms(&spec, now_ms, None, tz_offset_minutes, 3);
                let summary = format_schedule_spec_summary(&spec, tz_offset_minutes);
                let first_run = upcoming_runs
                    .first()
                    .map(|&ts| format_relative_run_time(ts, now_ms, tz_offset_minutes))
                    .unwrap_or_else(|| "即将运行".to_string());
                let status_line = if self.enabled {
                    format!("下次运行：{first_run} · {summary}")
                } else {
                    format!("已暂停 · 启用后将于 {first_run} 运行（{summary}）")
                };
                let can_peek = upcoming_runs.len() > 1;
                let peek_line = can_peek.then(|| {
                    let rest = upcoming_runs[1..]
                        .iter()
                        .map(|&ts| format_relative_run_time(ts, now_ms, tz_offset_minutes))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    format!("后续：{rest}")
                });
                ScheduleModalEvaluation {
                    spec: Ok(spec),
                    upcoming_runs,
                    summary,
                    status_line,
                    peek_line,
                    can_peek,
                }
            }
            Err(err) => ScheduleModalEvaluation {
                spec: Err(err.clone()),
                upcoming_runs: Vec::new(),
                summary: String::new(),
                status_line: err,
                peek_line: None,
                can_peek: false,
            },
        }
    }

    /// Builds a validated [`ScheduledTaskDraft`] ready for `UpsertScheduledTaskWithOptions`.
    pub fn build_draft(
        &self,
        prompt: &str,
        custom_name: &str,
        now_ms: i64,
        tz_offset_minutes: i32,
    ) -> Result<ScheduledTaskDraft, String> {
        let eval = self.evaluate_schedule(now_ms, tz_offset_minutes);
        let spec = eval.spec?;
        let trimmed_prompt = prompt.trim();
        if trimmed_prompt.is_empty() {
            return Err("请填写定时任务说明".into());
        }
        let resolved_name = {
            let trimmed = custom_name.trim();
            if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                extract_auto_task_name(trimmed_prompt)
                    .unwrap_or_else(|| derive_scheduled_task_name_from_prompt(trimmed_prompt))
            }
        };
        let primary = ScheduledTaskFallbackTarget {
            harness: self.harness,
            model_id: self.model_id.clone(),
            thinking_level: self.thinking_level,
        };
        let fallback_models = if self.fallback_enabled {
            normalize_fallback_targets(&primary, &self.fallback_models)
        } else {
            Vec::new()
        };
        // R224-05: Preserve persisted custom `fallback_triggers` even when `fallback_models` is empty
        // (normalize_fallback_triggers only falls back to defaults when the list itself is empty).
        let fallback_triggers = normalize_fallback_triggers(&self.fallback_triggers);
        let draft = ScheduledTaskDraft {
            id: self.editing_task_id.clone(),
            workspace_id: self.workspace_id.clone(),
            name: resolved_name,
            prompt: trimmed_prompt.to_string(),
            harness: self.harness,
            model_id: self.model_id.clone(),
            thinking_level: self.thinking_level,
            permission_mode: self.effective_permission_mode(),
            fallback_models,
            fallback_triggers,
            spec,
            enabled: self.enabled,
        };
        draft.normalized()
    }

    /// Validates, assigns a stable `task_id` (reusing `editing_task_id` or pre-generating a valid
    /// ID for creation), records `pending_save_task_id` + `pending_save_snapshot`, and enters the
    /// in-flight `saving` state (`R-224` R224-01 / R224-02).
    pub fn prepare_save_submission(
        &mut self,
        prompt: &str,
        custom_name: &str,
        now_ms: i64,
        tz_offset_minutes: i32,
    ) -> Result<ScheduledTaskDraft, String> {
        if !self.can_initiate_save() {
            return Err("当前状态不可提交保存".into());
        }
        let mut draft = self.build_draft(prompt, custom_name, now_ms, tz_offset_minutes)?;
        let target_id = self
            .editing_task_id
            .clone()
            .unwrap_or_else(|| generate_modal_scheduled_task_id(now_ms));
        draft.id = Some(target_id.clone());
        let normalized = draft.normalized()?;
        let snapshot = self.dirty_snapshot(prompt, custom_name);
        self.saving = true;
        self.pending_save_task_id = Some(target_id);
        self.pending_save_snapshot = Some(snapshot);
        self.feedback = None;
        self.active_picker = None;
        self.fallback_model_picker_slot = None;
        Ok(normalized)
    }

    /// Rolls back `saving` immediately when command dispatch fails (`R-224` R224-03).
    pub fn abort_save_dispatch_error(&mut self, raw_error: &str) {
        self.saving = false;
        self.pending_save_task_id = None;
        self.pending_save_snapshot = None;
        let sanitized = sanitize_sync_error_text(raw_error);
        self.sync_error_summary = Some(format!(
            "保存请求发送失败：{}",
            compact_single_line(&sanitized, 52)
        ));
        self.sync_error_detail = Some(sanitized);
        self.sync_detail_open = false;
    }

    /// Generates an equivalent `p4d-cli schedule create/update ...` command strictly from a valid
    /// schedule specification (`R-224` R224-06: rejects invalid schedules instead of fabricating a
    /// bogus `每天 09:00` command).
    pub fn try_format_equivalent_cli_command(
        &self,
        prompt: &str,
        custom_name: &str,
        shell: CliShellKind,
        now_ms: i64,
        tz_offset_minutes: i32,
    ) -> Result<String, String> {
        let eval = self.evaluate_schedule(now_ms, tz_offset_minutes);
        let spec = eval.spec?;
        let name = {
            let trimmed = custom_name.trim();
            if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                extract_auto_task_name(prompt).unwrap_or_default()
            }
        };
        let primary = ScheduledTaskFallbackTarget {
            harness: self.harness,
            model_id: self.model_id.clone(),
            thinking_level: self.thinking_level,
        };
        let fallback_models = if self.fallback_enabled {
            normalize_fallback_targets(&primary, &self.fallback_models)
        } else {
            Vec::new()
        };
        let fallback_triggers = normalize_fallback_triggers(&self.fallback_triggers);
        let draft = ScheduledTaskDraft {
            id: self.editing_task_id.clone(),
            workspace_id: self.workspace_id.clone(),
            name,
            prompt: prompt.trim().to_string(),
            harness: self.harness,
            model_id: self.model_id.clone(),
            thinking_level: self.thinking_level,
            permission_mode: self.effective_permission_mode(),
            fallback_models,
            fallback_triggers,
            spec,
            enabled: self.enabled,
        };
        Ok(format_scheduled_task_cli_command_with_tz(
            &draft,
            self.editing_task_id.as_deref(),
            shell,
            tz_offset_minutes,
        ))
    }

    /// Formats the compact one-line collapsed summary shown on the right side of「高级 ∨」.
    pub fn collapsed_advanced_summary(&self, store: &WorkbenchStore) -> String {
        let ws_name = workspace_display_name(store, &self.workspace_id);
        let model_short = short_model_display(store, self.harness, self.model_id.as_deref());
        let mut text = match self.thinking_level {
            Some(lvl) => format!("{ws_name} · {model_short} ({})", lvl.label()),
            None => format!("{ws_name} · {model_short}"),
        };
        if self.fallback_enabled && !self.fallback_models.is_empty() {
            let fb0 = &self.fallback_models[0];
            let fb_short = short_model_display(store, fb0.harness, fb0.model_id.as_deref());
            if self.fallback_models.len() > 1 {
                text.push_str(&format!(" ↪ {fb_short}+{}", self.fallback_models.len() - 1));
            } else {
                text.push_str(&format!(" ↪ {fb_short}"));
            }
        }
        text
    }

    /// Applies an authoritative [`CoreEvent::ScheduledTaskUpserted`] receipt (`WO-223`/`WO-224`/`R-224`).
    ///
    /// Strictly requires `self.saving && self.pending_save_task_id == Some(task.id)` so unrelated
    /// CLI/external task receipts never close the modal or hijack `editing_task_id`.
    /// Updates `baseline_snapshot` to `pending_save_snapshot` (not the live inputs at arrival time)
    /// so any edits typed by the user while saving was in flight remain dirty and keep the modal open.
    pub fn apply_upsert_receipt(
        &mut self,
        task: &ScheduledTaskRecord,
        trigger_error: Option<&str>,
        prompt: &str,
        custom_name: &str,
    ) -> ScheduledTaskUpsertOutcome {
        if !self.matches_pending_save_receipt(&task.id) {
            return ScheduledTaskUpsertOutcome::IgnoredExternalReceipt;
        }
        self.saving = false;
        self.pending_save_task_id = None;
        let saved_snapshot = self
            .pending_save_snapshot
            .take()
            .unwrap_or_else(|| self.dirty_snapshot(prompt, custom_name));
        self.editing_task_id = Some(task.id.clone());
        self.baseline_snapshot = saved_snapshot;

        let has_sync_problem = matches!(task.os_sync_state, OsSyncState::Error | OsSyncState::Drift);
        let trigger_err = trigger_error
            .map(sanitize_sync_error_text)
            .filter(|s| !s.is_empty());

        if has_sync_problem || trigger_err.is_some() {
            let summary = if has_sync_problem {
                summarize_os_sync_error(task.os_sync_state, task.os_sync_error.as_deref())
            } else {
                format!(
                    "已保存，立即触发失败（{}）",
                    compact_single_line(trigger_err.as_deref().unwrap_or("未知错误"), 44)
                )
            };
            let raw_detail = task
                .os_sync_error
                .as_deref()
                .map(sanitize_sync_error_text)
                .filter(|s| !s.is_empty())
                .or(trigger_err)
                .unwrap_or_else(|| task.os_sync_state.label_zh().to_string());
            self.sync_error_summary = Some(summary);
            self.sync_error_detail = Some(format!(
                "{raw_detail} · 任务 ID {} 已锁定，重试不会重复建单",
                task.id
            ));
            self.sync_detail_open = false;
            ScheduledTaskUpsertOutcome::KeepOpenWithSyncError
        } else {
            self.sync_error_summary = None;
            self.sync_error_detail = None;
            self.sync_detail_open = false;
            if self.is_dirty(prompt, custom_name) {
                ScheduledTaskUpsertOutcome::KeepOpenWithNewEdits
            } else {
                ScheduledTaskUpsertOutcome::CloseCleanly
            }
        }
    }

    /// Applies a core save error (`CoreEvent::Error`) while keeping the modal open with drafts intact.
    pub fn apply_save_error(&mut self, raw_message: &str) {
        self.saving = false;
        self.pending_save_task_id = None;
        self.pending_save_snapshot = None;
        let sanitized = sanitize_sync_error_text(raw_message);
        self.sync_error_summary = Some(format!(
            "保存失败：{}",
            compact_single_line(&sanitized, 56)
        ));
        self.sync_error_detail = Some(sanitized);
        self.sync_detail_open = false;
    }
}

fn default_fallback_candidate(
    primary_harness: HarnessKind,
    primary_model: Option<&str>,
    store: &WorkbenchStore,
    existing: &[ScheduledTaskFallbackTarget],
) -> ScheduledTaskFallbackTarget {
    let mut preferred_order: Vec<HarnessKind> = [
        HarnessKind::Codex,
        HarnessKind::Agy,
        HarnessKind::Pi,
        HarnessKind::OpenCode,
        HarnessKind::QwenCode,
        HarnessKind::Kilo,
        HarnessKind::Omp,
        HarnessKind::Cline,
    ]
    .into_iter()
    .filter(|&h| h != primary_harness)
    .collect();
    preferred_order.push(primary_harness);
    let primary = ScheduledTaskFallbackTarget {
        harness: primary_harness,
        model_id: primary_model.map(str::to_string),
        thinking_level: None,
    }
    .normalized();
    for &h in &preferred_order {
        let model_id = store.models_for_harness(h).into_iter().next().map(|m| m.id);
        let levels = store.available_thinking_levels_for_model(h, model_id.as_deref());
        let thinking = levels
            .iter()
            .copied()
            .find(|l| *l == ThinkingLevel::High)
            .or_else(|| levels.first().copied());
        let candidate = ScheduledTaskFallbackTarget {
            harness: h,
            model_id,
            thinking_level: thinking,
        };
        if candidate.harness != primary.harness
            && !existing.iter().any(|e| e.harness == candidate.harness && e.model_id == candidate.model_id)
        {
            return candidate;
        }
    }
    ScheduledTaskFallbackTarget {
        harness: preferred_order[0],
        model_id: None,
        thinking_level: Some(ThinkingLevel::High),
    }
}

fn workspace_display_name(store: &WorkbenchStore, workspace_id: &str) -> String {
    store
        .workspaces
        .iter()
        .find(|w| w.id == workspace_id)
        .map(|w| w.name.clone())
        .unwrap_or_else(|| workspace_id.to_string())
}

fn full_model_display(
    store: &WorkbenchStore,
    harness: HarnessKind,
    model_id: Option<&str>,
) -> String {
    let eng = display_harness_name(harness);
    match model_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => format!("{eng} · 跟随默认"),
        Some(id) => {
            let label = store
                .models_for_harness(harness)
                .into_iter()
                .find(|m| m.id.eq_ignore_ascii_case(id))
                .map(|m| m.label)
                .unwrap_or_else(|| id.to_string());
            format!("{eng} · {label}")
        }
    }
}

fn short_model_display(
    store: &WorkbenchStore,
    harness: HarnessKind,
    model_id: Option<&str>,
) -> String {
    match model_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => format!("{} 默认", display_harness_name(harness)),
        Some(id) => store
            .models_for_harness(harness)
            .into_iter()
            .find(|m| m.id.eq_ignore_ascii_case(id))
            .map(|m| m.label)
            .unwrap_or_else(|| id.to_string()),
    }
}

/// Parses separated Codex-minimal modal schedule fields into a [`ScheduleSpec`].
#[allow(clippy::too_many_arguments)]
pub fn parse_modal_fields_to_spec(
    mode: ScheduledTaskModalMode,
    raw_time: &str,
    weekdays: &BTreeSet<ScheduleWeekday>,
    raw_interval_val: &str,
    interval_unit: ScheduledIntervalUnit,
    raw_once_date: &str,
    raw_cron: &str,
    tz_offset_minutes: i32,
) -> Result<ScheduleSpec, String> {
    match mode {
        ScheduledTaskModalMode::Daily => {
            let (hour, minute, _) = parse_and_normalize_hh_mm(raw_time)?;
            ScheduleSpec::Daily { hour, minute }.normalized()
        }
        ScheduledTaskModalMode::Workdays => {
            let (hour, minute, _) = parse_and_normalize_hh_mm(raw_time)?;
            ScheduleSpec::Weekly {
                weekdays: vec![
                    ScheduleWeekday::Mon,
                    ScheduleWeekday::Tue,
                    ScheduleWeekday::Wed,
                    ScheduleWeekday::Thu,
                    ScheduleWeekday::Fri,
                ],
                hour,
                minute,
            }
            .normalized()
        }
        ScheduledTaskModalMode::Weekly => {
            let (hour, minute, _) = parse_and_normalize_hh_mm(raw_time)?;
            let days: Vec<ScheduleWeekday> = weekdays.iter().copied().collect();
            if days.is_empty() {
                return Err("请至少选择一个运行星期".into());
            }
            ScheduleSpec::Weekly {
                weekdays: days,
                hour,
                minute,
            }
            .normalized()
        }
        ScheduledTaskModalMode::Interval => {
            let trimmed = raw_interval_val.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err("间隔数值需为正整数".into());
            }
            let val = trimmed
                .parse::<u32>()
                .map_err(|_| "间隔数值需为正整数".to_string())?;
            let total = val
                .checked_mul(interval_unit.factor_minutes())
                .ok_or_else(|| "间隔范围需在 1 分钟至 7 天（10080 分钟）之间".to_string())?;
            if !(MIN_INTERVAL_MINUTES..=MAX_INTERVAL_MINUTES).contains(&total) {
                return Err("间隔范围需在 1 分钟至 7 天（10080 分钟）之间".into());
            }
            ScheduleSpec::Interval {
                every_minutes: total,
            }
            .normalized()
        }
        ScheduledTaskModalMode::Once => {
            let (year, month, day) = parse_strict_local_date(raw_once_date)?;
            let (hour, minute, _) = parse_and_normalize_hh_mm(raw_time)?;
            let run_at_ms = local_civil_to_epoch_ms(
                year,
                month,
                day,
                u32::from(hour),
                u32::from(minute),
                tz_offset_minutes,
            );
            ScheduleSpec::Once { run_at_ms }.normalized()
        }
        ScheduledTaskModalMode::Cron => ScheduleSpec::Cron {
            expr: raw_cron.trim().to_string(),
        }
        .normalized(),
    }
}

/// Parses single-string modal schedule inputs into a validated [`ScheduleSpec`] (legacy test helper).
#[cfg(test)]
pub fn parse_scheduled_task_modal_spec(
    mode: ScheduledTaskModalMode,
    raw_value: &str,
    weekdays: &BTreeSet<ScheduleWeekday>,
    tz_offset_minutes: i32,
) -> Result<ScheduleSpec, String> {
    let trimmed = raw_value.trim();
    match mode {
        ScheduledTaskModalMode::Interval => parse_modal_fields_to_spec(
            mode,
            "09:00",
            weekdays,
            trimmed,
            ScheduledIntervalUnit::Minutes,
            "",
            "",
            tz_offset_minutes,
        ),
        ScheduledTaskModalMode::Daily
        | ScheduledTaskModalMode::Workdays
        | ScheduledTaskModalMode::Weekly => parse_modal_fields_to_spec(
            mode,
            trimmed,
            weekdays,
            "2",
            ScheduledIntervalUnit::Hours,
            "",
            "",
            tz_offset_minutes,
        ),
        ScheduledTaskModalMode::Once => {
            let (date_part, time_part) = trimmed
                .split_once(' ')
                .or_else(|| trimmed.split_once('T'))
                .ok_or_else(|| {
                    "请按 YYYY-MM-DD HH:MM 格式输入执行时间（例如 2026-12-26 09:00）".to_string()
                })?;
            parse_modal_fields_to_spec(
                mode,
                time_part.trim(),
                weekdays,
                "2",
                ScheduledIntervalUnit::Hours,
                date_part.trim(),
                "",
                tz_offset_minutes,
            )
        }
        ScheduledTaskModalMode::Cron => parse_modal_fields_to_spec(
            mode,
            "09:00",
            weekdays,
            "2",
            ScheduledIntervalUnit::Hours,
            "",
            trimmed,
            tz_offset_minutes,
        ),
    }
}

/// Pure policy deciding whether finishing a turn marks a thread unread (`WO-029` / `WO-159`).
///
/// Scheduled task threads stay completely silent on normal completion (zero unread dot, zero
/// bolding, zero interrupting toast). Failures are rendered via the dedicated high-visibility
/// failure state on both the scheduled-task row and session top banner instead.
pub const fn should_mark_thread_unread_on_turn_finish(
    is_scheduled_task_thread: bool,
    _outcome: TurnOutcome,
    is_currently_viewing: bool,
) -> bool {
    if is_scheduled_task_thread {
        return false;
    }
    !is_currently_viewing
}

/// Pure policy confirming that normal scheduled task completion NEVER emits a popup notification.
#[cfg(test)]
pub const fn should_notify_scheduled_task_completion(status: ScheduledRunStatus) -> bool {
    let _ = status;
    false
}

/// Pure, unit-testable view model for one row in the sidebar「定时任务」section (`WO-159`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledTaskRowViewModel {
    pub task_id: String,
    pub name: String,
    pub workspace_id: String,
    pub harness: HarnessKind,
    pub enabled: bool,
    pub is_running: bool,
    pub is_selected: bool,
    pub show_failure_alert: bool,
    pub failure_badge_label: Option<String>,
    pub failure_reason_summary: Option<String>,
    /// Always `false` for normal/succeeded scheduled tasks (silent completion invariant).
    pub show_unread_dot: bool,
    /// Only bold when selected or actively alerting failure — NEVER bold on silent success.
    pub title_bold: bool,
    pub trailing_next_run_label: String,
    pub schedule_summary: String,
    pub os_sync_state: OsSyncState,
    pub os_sync_label: String,
    pub last_thread_id: Option<String>,
    pub font_size_px: f32,
}

/// Builds the pure sidebar row view model for `task` (`WO-159`).
pub fn build_scheduled_task_row_view_model(
    task: &ScheduledTaskRecord,
    active_thread_id: Option<&str>,
    now_ms: i64,
    tz_offset_minutes: i32,
    ui_font_size_px: f32,
) -> ScheduledTaskRowViewModel {
    let is_selected = active_thread_id.is_some_and(|aid| {
        task.last_thread_id
            .as_deref()
            .is_some_and(|lt| lt == aid)
    });
    let show_failure_alert = task.is_last_run_failed();
    let failure_badge_label = show_failure_alert.then(|| {
        if task.consecutive_failures > 1 {
            format!("失败 ×{}", task.consecutive_failures)
        } else {
            "失败".to_string()
        }
    });
    let failure_reason_summary = task
        .failure_reason_summary()
        .map(|s| compact_single_line(s, 72));
    let trailing_next_run_label =
        format_next_run_compact(task.next_run_at_ms, task.enabled, now_ms, tz_offset_minutes);
    let schedule_summary = format_schedule_spec_summary(&task.spec, tz_offset_minutes);

    ScheduledTaskRowViewModel {
        task_id: task.id.clone(),
        name: task.name.clone(),
        workspace_id: task.workspace_id.clone(),
        harness: task.harness,
        enabled: task.enabled,
        is_running: task.is_running(),
        is_selected,
        show_failure_alert,
        failure_badge_label,
        failure_reason_summary,
        show_unread_dot: false,
        title_bold: is_selected || show_failure_alert,
        trailing_next_run_label,
        schedule_summary,
        os_sync_state: task.os_sync_state,
        os_sync_label: task.os_sync_state.label_zh().to_string(),
        last_thread_id: task.last_thread_id.clone(),
        font_size_px: ui_font_size_px.max(MIN_FONT_SIZE_DIP),
    }
}

/// Pure, unit-testable view model for the session-top scheduled-task banner (`WO-159`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskBannerViewModel {
    pub task_id: String,
    pub task_name: String,
    pub is_failure_alert: bool,
    pub failure_headline: Option<String>,
    pub failure_reason: Option<String>,
    pub schedule_summary: String,
    pub next_run_label: String,
    pub os_backend_label: String,
    pub os_sync_label: String,
    pub os_sync_is_error: bool,
    pub os_sync_error: Option<String>,
    pub recent_runs: Vec<ScheduledTaskRunRecord>,
    pub active_thread_id: String,
}

/// Builds the session-top scheduled-task banner projection for `active_thread_id` (`WO-159`).
pub fn build_scheduled_task_banner_view_model(
    task: &ScheduledTaskRecord,
    runs: &[ScheduledTaskRunRecord],
    active_thread_id: &str,
    now_ms: i64,
    tz_offset_minutes: i32,
) -> ScheduledTaskBannerViewModel {
    let viewing_run = runs
        .iter()
        .find(|r| r.thread_id.as_deref() == Some(active_thread_id));
    let viewing_failed = viewing_run.is_some_and(|r| r.status == ScheduledRunStatus::Failed);
    let is_failure_alert = viewing_failed || task.is_last_run_failed();
    let failure_headline = is_failure_alert.then(|| {
        if task.consecutive_failures > 1 {
            format!(
                "定时任务连续失败 {} 次 · {}",
                task.consecutive_failures, task.name
            )
        } else {
            format!("定时任务执行失败 · {}", task.name)
        }
    });
    let failure_reason = if is_failure_alert {
        viewing_run
            .and_then(|r| r.error_summary.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| task.failure_reason_summary())
            .map(|s| compact_single_line(s, 180))
    } else {
        None
    };

    ScheduledTaskBannerViewModel {
        task_id: task.id.clone(),
        task_name: task.name.clone(),
        is_failure_alert,
        failure_headline,
        failure_reason,
        schedule_summary: format_schedule_spec_summary(&task.spec, tz_offset_minutes),
        next_run_label: format_next_run_compact(
            task.next_run_at_ms,
            task.enabled,
            now_ms,
            tz_offset_minutes,
        ),
        os_backend_label: task.os_scheduler_backend.label_zh().to_string(),
        os_sync_label: task.os_sync_state.label_zh().to_string(),
        os_sync_is_error: task.os_sync_state == OsSyncState::Error,
        os_sync_error: task.os_sync_error.clone(),
        recent_runs: runs.iter().take(6).cloned().collect(),
        active_thread_id: active_thread_id.to_string(),
    }
}

/// Linked remote scheduled-task thread rendered inside the sidebar「定时任务」section (`WO-182`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteScheduledLinkedThread {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub title: String,
    pub harness: HarnessKind,
    pub state: ThreadRunState,
    pub is_selected: bool,
    pub updated_label: String,
}

/// Pure, unit-testable view model for one remote scheduled task row in the sidebar「定时任务」
/// section (`WO-182`), matching [`ScheduledTaskRowViewModel`]'s restrained visual contract.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteScheduledTaskRowViewModel {
    pub host_id: String,
    pub host_display_name: String,
    pub peer_status: PeerConnectionStatus,
    pub task_id: String,
    pub shared_workspace_id: String,
    pub workspace_name: String,
    pub name: String,
    pub harness: HarnessKind,
    pub enabled: bool,
    pub is_running: bool,
    pub is_selected: bool,
    pub show_failure_alert: bool,
    pub failure_badge_label: Option<String>,
    pub failure_reason_summary: Option<String>,
    pub title_bold: bool,
    pub trailing_next_run_label: String,
    pub schedule_summary: String,
    pub primary_thread_id: Option<String>,
    pub linked_threads: Vec<RemoteScheduledLinkedThread>,
    /// `true` when backed by a synced `RemoteScheduledTaskSummary` supporting Run & Toggle RPCs.
    pub can_control: bool,
    pub font_size_px: f32,
}

/// Builds the pure sidebar view model rows for remote scheduled tasks and remote scheduled-task
/// sessions under `host_filter` (`WO-182`).
///
/// - `Local` filter returns empty;
/// - Hosts listed in `unsupported_hosts` (legacy hosts that returned `supported == false`) are
///   silently skipped without errors;
/// - Remote threads carrying `scheduled_task_id` (or matching `task.last_thread_id`) are grouped
///   under their remote scheduled task entry so they appear in「定时任务」instead of polluting
///   regular workspaces.
pub fn build_remote_scheduled_task_rows(
    store: &WorkbenchStore,
    host_filter: &SidebarHostFilter,
    unsupported_hosts: &BTreeSet<String>,
    now_ms: i64,
    tz_offset_minutes: i32,
    ui_font_size_px: f32,
) -> Vec<RemoteScheduledTaskRowViewModel> {
    let effective_filter = resolve_sidebar_host_filter(host_filter, &store.paired_peers);
    if matches!(effective_filter, SidebarHostFilter::Local) {
        return Vec::new();
    }
    let query = store.filter.search_query.trim().to_lowercase();
    let font_size_px = ui_font_size_px.max(MIN_FONT_SIZE_DIP);
    let mut rows = Vec::new();

    for peer in &store.paired_peers {
        if peer.revoked || !is_controllable_remote_host(peer) {
            continue;
        }
        if let SidebarHostFilter::Remote(ref target) = effective_filter
            && target != &peer.host_id
        {
            continue;
        }
        if unsupported_hosts.contains(&peer.host_id) {
            continue;
        }
        let Some(host_state) = store.remote_host_states.get(&peer.host_id) else {
            continue;
        };
        let peer_status = store.peer_connection_status(peer);
        let host_display_name = store.peer_display_name(&peer.host_id);
        let active_remote_tid = store
            .active_remote_thread
            .as_ref()
            .filter(|v| v.host_id == peer.host_id)
            .map(|v| v.summary.thread_id.as_str());

        let mut all_threads: Vec<&RemoteThreadSummary> = host_state.threads.iter().collect();
        if let Some(active) = store.active_remote_thread.as_ref()
            && active.host_id == peer.host_id
            && !all_threads
                .iter()
                .any(|t| t.thread_id == active.summary.thread_id)
        {
            all_threads.push(&active.summary);
        }

        let mut threads_by_task: BTreeMap<String, Vec<&RemoteThreadSummary>> = BTreeMap::new();
        for &rt in &all_threads {
            if let Some(task_id) = rt
                .scheduled_task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                threads_by_task
                    .entry(task_id.to_string())
                    .or_default()
                    .push(rt);
            } else if let Some(task) = host_state
                .scheduled_tasks
                .iter()
                .find(|task| task.last_thread_id.as_deref() == Some(rt.thread_id.as_str()))
            {
                threads_by_task
                    .entry(task.task_id.clone())
                    .or_default()
                    .push(rt);
            }
        }
        for list in threads_by_task.values_mut() {
            list.sort_by(|a, b| {
                b.updated_at_ms
                    .cmp(&a.updated_at_ms)
                    .then_with(|| a.thread_id.cmp(&b.thread_id))
            });
            list.dedup_by(|a, b| a.thread_id == b.thread_id);
        }

        let mut seen_task_ids: BTreeSet<String> = BTreeSet::new();
        for task in &host_state.scheduled_tasks {
            seen_task_ids.insert(task.task_id.clone());
            let linked_raw = threads_by_task
                .remove(&task.task_id)
                .unwrap_or_default();
            let linked_threads: Vec<RemoteScheduledLinkedThread> = linked_raw
                .iter()
                .map(|rt| RemoteScheduledLinkedThread {
                    host_id: peer.host_id.clone(),
                    shared_workspace_id: rt.shared_workspace_id.clone(),
                    thread_id: rt.thread_id.clone(),
                    title: rt.title.clone(),
                    harness: rt.harness,
                    state: rt.state.clone(),
                    is_selected: active_remote_tid == Some(rt.thread_id.as_str()),
                    updated_label: rt.updated_label.clone(),
                })
                .collect();

            if !query.is_empty() {
                let matched = task.name.to_lowercase().contains(&query)
                    || task.prompt.to_lowercase().contains(&query)
                    || task.workspace_name.to_lowercase().contains(&query)
                    || task.shared_workspace_id.to_lowercase().contains(&query)
                    || host_display_name.to_lowercase().contains(&query)
                    || linked_threads
                        .iter()
                        .any(|t| t.title.to_lowercase().contains(&query));
                if !matched {
                    continue;
                }
            }

            let primary_thread_id = task
                .last_thread_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .or_else(|| linked_threads.first().map(|t| t.thread_id.clone()));
            let is_running = task.last_run_status == Some(ScheduledRunStatus::Running)
                || linked_threads.iter().any(|t| t.state.is_running());
            let is_selected = active_remote_tid.is_some_and(|aid| {
                primary_thread_id.as_deref() == Some(aid)
                    || linked_threads.iter().any(|t| t.thread_id == aid)
            });
            let show_failure_alert = task.last_run_status == Some(ScheduledRunStatus::Failed);
            let failure_badge_label = show_failure_alert.then(|| {
                if task.consecutive_failures > 1 {
                    format!("失败 ×{}", task.consecutive_failures)
                } else {
                    "失败".to_string()
                }
            });
            let failure_reason_summary = show_failure_alert
                .then(|| {
                    task.last_error
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| compact_single_line(s, 72))
                })
                .flatten();
            let trailing_next_run_label = format_next_run_compact(
                task.next_run_at_ms,
                task.enabled,
                now_ms,
                tz_offset_minutes,
            );
            let schedule_summary = format_schedule_spec_summary(&task.spec, tz_offset_minutes);

            rows.push(RemoteScheduledTaskRowViewModel {
                host_id: peer.host_id.clone(),
                host_display_name: host_display_name.clone(),
                peer_status,
                task_id: task.task_id.clone(),
                shared_workspace_id: task.shared_workspace_id.clone(),
                workspace_name: task.workspace_name.clone(),
                name: task.name.clone(),
                harness: task.harness,
                enabled: task.enabled,
                is_running,
                is_selected,
                show_failure_alert,
                failure_badge_label,
                failure_reason_summary,
                title_bold: is_selected || show_failure_alert,
                trailing_next_run_label,
                schedule_summary,
                primary_thread_id,
                linked_threads,
                can_control: true,
                font_size_px,
            });
        }

        // Preserve remote threads tagged with `scheduled_task_id` even before `list_scheduled_tasks`
        // settles (or when a host has orphaned historical scheduled threads) so they stay inside
        //「定时任务」rather than leaking into regular workspaces.
        for (task_id, linked_raw) in threads_by_task {
            if seen_task_ids.contains(&task_id) || linked_raw.is_empty() {
                continue;
            }
            let first = linked_raw[0];
            let task_name = linked_raw
                .iter()
                .find_map(|rt| {
                    rt.scheduled_task_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| first.title.clone());
            let ws_name = host_state
                .shared_workspaces
                .iter()
                .find(|sw| sw.shared_workspace_id == first.shared_workspace_id)
                .map(|sw| sw.name.clone())
                .unwrap_or_else(|| first.shared_workspace_id.clone());
            let linked_threads: Vec<RemoteScheduledLinkedThread> = linked_raw
                .iter()
                .filter(|rt| is_remote_scheduled_task_thread(rt))
                .map(|rt| RemoteScheduledLinkedThread {
                    host_id: peer.host_id.clone(),
                    shared_workspace_id: rt.shared_workspace_id.clone(),
                    thread_id: rt.thread_id.clone(),
                    title: rt.title.clone(),
                    harness: rt.harness,
                    state: rt.state.clone(),
                    is_selected: active_remote_tid == Some(rt.thread_id.as_str()),
                    updated_label: rt.updated_label.clone(),
                })
                .collect();
            if linked_threads.is_empty() {
                continue;
            }
            if !query.is_empty() {
                let matched = task_name.to_lowercase().contains(&query)
                    || ws_name.to_lowercase().contains(&query)
                    || host_display_name.to_lowercase().contains(&query)
                    || linked_threads
                        .iter()
                        .any(|t| t.title.to_lowercase().contains(&query));
                if !matched {
                    continue;
                }
            }
            let is_running = linked_threads.iter().any(|t| t.state.is_running());
            let is_selected = linked_threads.iter().any(|t| t.is_selected);
            let primary_thread_id = linked_threads.first().map(|t| t.thread_id.clone());
            rows.push(RemoteScheduledTaskRowViewModel {
                host_id: peer.host_id.clone(),
                host_display_name: host_display_name.clone(),
                peer_status,
                task_id,
                shared_workspace_id: first.shared_workspace_id.clone(),
                workspace_name: ws_name,
                name: task_name,
                harness: first.harness,
                enabled: true,
                is_running,
                is_selected,
                show_failure_alert: false,
                failure_badge_label: None,
                failure_reason_summary: None,
                title_bold: is_selected,
                trailing_next_run_label: first.updated_label.clone(),
                schedule_summary: "远端定时任务".to_string(),
                primary_thread_id,
                linked_threads,
                can_control: false,
                font_size_px,
            });
        }
    }

    rows
}

/// Renders the sidebar「定时任务」section scoped by `effective_filter` (`Local` / `Remote(host_id)` / `All`),
/// rendering remote scheduled tasks & linked remote scheduled threads with the exact same restrained
/// visual design as local scheduled tasks (`WO-159`, `WO-182`).
pub fn render_scheduled_tasks_section(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    collapsed: bool,
    effective_filter: &SidebarHostFilter,
    remote_unsupported_hosts: &BTreeSet<String>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let now_ms = unix_epoch_ms();
    let tz = local_tz_offset_minutes_at(now_ms);
    let font_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
    let show_local = matches!(
        effective_filter,
        SidebarHostFilter::Local | SidebarHostFilter::All
    );
    let active_tid = store
        .active_thread_id
        .as_deref()
        .filter(|_| store.active_remote_thread.is_none());
    let query = store.filter.search_query.trim().to_lowercase();
    let local_rows: Vec<ScheduledTaskRowViewModel> = if show_local {
        store
            .scheduled_tasks
            .iter()
            .filter(|task| {
                if query.is_empty() {
                    true
                } else {
                    task.name.to_lowercase().contains(&query)
                        || task.prompt.to_lowercase().contains(&query)
                }
            })
            .map(|task| {
                let mut vm = build_scheduled_task_row_view_model(
                    task,
                    active_tid,
                    now_ms,
                    tz,
                    theme.typo.ui_size,
                );
                // Also highlight row when viewing any historical run thread belonging to this task.
                if !vm.is_selected
                    && let Some(aid) = active_tid
                    && store.scheduled_thread_links.get(aid).map(String::as_str)
                        == Some(task.id.as_str())
                {
                    vm.is_selected = true;
                    vm.title_bold = true;
                }
                vm
            })
            .collect()
    } else {
        Vec::new()
    };
    let remote_rows = build_remote_scheduled_task_rows(
        store,
        effective_filter,
        remote_unsupported_hosts,
        now_ms,
        tz,
        theme.typo.ui_size,
    );
    let show_remote_host_tag = matches!(effective_filter, SidebarHostFilter::All);
    let selected_remote_host_id = effective_filter.remote_host_id().map(str::to_string);

    let total_count = local_rows.len() + remote_rows.len();
    let failed_count = local_rows.iter().filter(|r| r.show_failure_alert).count()
        + remote_rows.iter().filter(|r| r.show_failure_alert).count();
    let chevron = if collapsed {
        IconName::ChevronRight
    } else {
        IconName::ChevronDown
    };
    let on_bad_fg = gpui::Hsla::from(rgb(theme.palette.on_signal_fg(theme.palette.bad)));

    div()
        .id("sidebar-scheduled-tasks-section")
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .id("sidebar-scheduled-tasks-header")
                .min_h(px(32.))
                .pl(px(6.))
                .pr(px(4.))
                .rounded(px(6.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_scheduled_tasks_section_collapsed(cx);
                }))
                .child(
                    svg()
                        .path(chevron.path())
                        .size(px(12.))
                        .text_color(theme.text_ghost)
                        .flex_shrink_0(),
                )
                .child(
                    svg()
                        .path(IconName::Clock.path())
                        .size(px(14.))
                        .text_color(if failed_count > 0 {
                            theme.bad
                        } else {
                            theme.text_muted
                        })
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .text_size(font_px)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted)
                        .child("定时任务"),
                )
                .when(total_count > 0, |hdr| {
                    hdr.child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(font_px)
                            .text_color(theme.text_faint)
                            .child(total_count.to_string()),
                    )
                })
                .when(failed_count > 0, |hdr| {
                    hdr.child(
                        div()
                            .id("sidebar-scheduled-failed-pill")
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(theme.r_chip)
                            .bg(theme.bad)
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(3.))
                            .text_size(font_px)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(on_bad_fg)
                            .child(format!("失败 {failed_count}")),
                    )
                })
                .child(div().flex_1())
                .when(show_local, |hdr| {
                    hdr.child(
                        div()
                            .id("btn-scheduled-tasks-sync")
                            .size(px(24.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme.active))
                            .tooltip(|window, cx| {
                                Tooltip::new("立即与系统计划任务双向核对同步").build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_scheduled_tasks_with_os(cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(IconName::RefreshCw.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-scheduled-tasks-add")
                            .size(px(24.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme.active))
                            .tooltip(|window, cx| {
                                Tooltip::new("新建系统级定时任务").build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_create_scheduled_task_modal(window, cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(IconName::Plus.path())
                                    .size(px(14.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                })
                .when_some(selected_remote_host_id, |hdr, host_refresh| {
                    hdr.child(
                        div()
                            .id("btn-remote-scheduled-tasks-refresh")
                            .size(px(24.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme.active))
                            .tooltip(|window, cx| {
                                Tooltip::new("刷新远端定时任务列表").build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.refresh_remote_scheduled_tasks(host_refresh.clone(), cx);
                                cx.stop_propagation();
                            }))
                            .child(
                                svg()
                                    .path(IconName::RefreshCw.path())
                                    .size(px(13.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                }),
        )
        .when(!collapsed, |sec| {
            if local_rows.is_empty() && remote_rows.is_empty() {
                if show_local {
                    sec.child(
                        div()
                            .id("btn-scheduled-tasks-empty-new")
                            .ml(px(10.))
                            .px(px(8.))
                            .min_h(px(32.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .text_size(font_px)
                            .text_color(theme.text_faint)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_create_scheduled_task_modal(window, cx);
                            }))
                            .child(
                                svg()
                                    .path(IconName::Plus.path())
                                    .size(px(13.))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0(),
                            )
                            .child("暂无定时任务 · 点击新建"),
                    )
                } else {
                    sec
                }
            } else {
                sec.children(local_rows.into_iter().map(|vm| {
                    render_scheduled_task_row(theme, vm, on_bad_fg, cx)
                }))
                .children(remote_rows.into_iter().enumerate().map(|(idx, vm)| {
                    render_remote_scheduled_task_row(
                        theme,
                        vm,
                        idx,
                        show_remote_host_tag,
                        on_bad_fg,
                        cx,
                    )
                }))
            }
        })
        .into_any_element()
}

fn render_remote_scheduled_task_row(
    theme: &GpuiTheme,
    vm: RemoteScheduledTaskRowViewModel,
    row_idx: usize,
    show_host_tag: bool,
    on_bad_fg: gpui::Hsla,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let font_px = px(vm.font_size_px.max(MIN_FONT_SIZE_DIP));
    let host_open = vm.host_id.clone();
    let task_open = vm.task_id.clone();
    let sw_open = vm.shared_workspace_id.clone();
    let primary_tid_open = vm.primary_thread_id.clone();
    let host_run = vm.host_id.clone();
    let task_run = vm.task_id.clone();
    let sw_run = vm.shared_workspace_id.clone();
    let host_toggle = vm.host_id.clone();
    let task_toggle = vm.task_id.clone();
    let sw_toggle = vm.shared_workspace_id.clone();
    let next_enabled = !vm.enabled;
    let show_failure_alert = vm.show_failure_alert;
    let is_offline = matches!(
        vm.peer_status,
        PeerConnectionStatus::Offline | PeerConnectionStatus::Revoked
    );
    let group_name = SharedString::from(format!(
        "remote-sched-row-grp-{}-{}-{}",
        row_idx, vm.host_id, vm.task_id
    ));
    let harness_icon = SidebarHarnessIcon::from_harness_and_model(vm.harness, None);
    let hover_bg = if vm.show_failure_alert {
        theme.bad.opacity(0.22)
    } else if vm.is_selected {
        theme.raised
    } else {
        theme.hover
    };

    let mut tooltip = format!(
        "{} · {}\n远端主机：{} ({}) · 工作区：{}\n周期：{} · {}",
        vm.name,
        harness_icon.label(),
        vm.host_display_name,
        vm.peer_status.label(),
        vm.workspace_name,
        vm.schedule_summary,
        vm.trailing_next_run_label,
    );
    if let Some(ref err) = vm.failure_reason_summary {
        tooltip.push_str(&format!("\n最近失败原因：{err}"));
    }

    let hover_actions = vm.can_control.then(|| {
        div()
            .absolute()
            .right(px(4.))
            .top(px(4.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.))
            .px(px(3.))
            .py(px(2.))
            .rounded(px(5.))
            .bg(theme.raised)
            .border_1()
            .border_color(theme.line_strong)
            .shadow(theme.sh_xs.clone())
            .opacity(0.)
            .group_hover(group_name.clone(), |s| s.opacity(1.))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "btn-remote-sched-run-{row_idx}-{}",
                        vm.task_id
                    )))
                    .size(px(22.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .tooltip(move |window, cx| {
                        Tooltip::new(if show_failure_alert {
                            "立即重试远端定时任务"
                        } else {
                            "立即运行远端定时任务"
                        })
                        .build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.run_remote_scheduled_task(
                            host_run.clone(),
                            task_run.clone(),
                            Some(sw_run.clone()),
                            cx,
                        );
                        cx.stop_propagation();
                    }))
                    .child(
                        svg()
                            .path(if vm.show_failure_alert {
                                IconName::RotateCcw.path()
                            } else {
                                IconName::Zap.path()
                            })
                            .size(px(13.))
                            .text_color(if vm.show_failure_alert {
                                theme.bad
                            } else {
                                theme.text_muted
                            }),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "btn-remote-sched-toggle-{row_idx}-{}",
                        vm.task_id
                    )))
                    .size(px(22.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|s| s.bg(theme.hover))
                    .tooltip(move |window, cx| {
                        Tooltip::new(if next_enabled {
                            "启用远端定时任务"
                        } else {
                            "暂停远端定时任务"
                        })
                        .build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_remote_scheduled_task(
                            host_toggle.clone(),
                            task_toggle.clone(),
                            Some(sw_toggle.clone()),
                            next_enabled,
                            cx,
                        );
                        cx.stop_propagation();
                    }))
                    .child(
                        svg()
                            .path(if vm.enabled {
                                IconName::TimerOff.path()
                            } else {
                                IconName::Clock.path()
                            })
                            .size(px(12.))
                            .text_color(theme.text_muted),
                    ),
            )
    });

    let linked_threads = vm.linked_threads;
    let host_chip_label = format!("@{}", format_short_host_tag(&vm.host_display_name));

    div()
        .id(SharedString::from(format!(
            "remote-scheduled-task-card-{row_idx}-{}",
            vm.task_id
        )))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .id(SharedString::from(format!(
                    "remote-scheduled-task-row-{row_idx}-{}",
                    vm.task_id
                )))
                .group(group_name)
                .relative()
                .w_full()
                .rounded(px(7.))
                .overflow_hidden()
                .cursor_pointer()
                .border_1()
                .border_color(if vm.show_failure_alert {
                    theme.bad.opacity(0.70)
                } else if vm.is_selected {
                    theme.line_strong
                } else {
                    theme.panel.opacity(0.0)
                })
                .bg(if vm.show_failure_alert {
                    theme.bad.opacity(0.14)
                } else if vm.is_selected {
                    theme.active
                } else {
                    theme.panel.opacity(0.0)
                })
                .hover(move |s| s.bg(hover_bg))
                .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_remote_scheduled_task_entry(
                        host_open.clone(),
                        task_open.clone(),
                        Some(sw_open.clone()),
                        primary_tid_open.clone(),
                        window,
                        cx,
                    );
                }))
                .flex()
                .flex_row()
                .items_stretch()
                .when(vm.show_failure_alert, |row| {
                    row.child(div().w(px(4.)).flex_shrink_0().bg(theme.bad))
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .pl(px(8.))
                        .pr(px(8.))
                        .py(px(6.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .child(if vm.show_failure_alert {
                                    svg()
                                        .path(IconName::CircleAlert.path())
                                        .size(px(16.))
                                        .text_color(theme.bad)
                                        .flex_shrink_0()
                                        .into_any_element()
                                } else {
                                    render_harness_icon(theme, harness_icon, 15.0)
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate()
                                        .text_size(font_px)
                                        .font_weight(if vm.title_bold {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .text_color(if is_offline {
                                            theme.text_ghost
                                        } else if vm.show_failure_alert {
                                            theme.text
                                        } else if !vm.enabled {
                                            theme.text_faint
                                        } else {
                                            theme.text
                                        })
                                        .child(vm.name),
                                )
                                .when(show_host_tag, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(5.))
                                            .py(px(1.))
                                            .rounded(theme.r_chip)
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .text_size(font_px)
                                            .text_color(theme.text_faint)
                                            .whitespace_nowrap()
                                            .child(host_chip_label.clone()),
                                    )
                                })
                                .child(if let Some(fail_badge) = vm.failure_badge_label {
                                    div()
                                        .flex_shrink_0()
                                        .px(px(6.))
                                        .py(px(1.))
                                        .rounded(theme.r_chip)
                                        .bg(theme.bad)
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(on_bad_fg)
                                        .whitespace_nowrap()
                                        .child(fail_badge)
                                        .into_any_element()
                                } else if vm.is_running {
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .child(render_doing_glint(theme, false))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.good_ink)
                                                .whitespace_nowrap()
                                                .child("运行中"),
                                        )
                                        .into_any_element()
                                } else {
                                    div()
                                        .flex_shrink_0()
                                        .font(theme.fonts.mono_font.clone())
                                        .font_features(theme.tabular_nums())
                                        .text_size(font_px)
                                        .text_color(theme.text_muted)
                                        .whitespace_nowrap()
                                        .child(vm.trailing_next_run_label)
                                        .into_any_element()
                                }),
                        )
                        .when_some(vm.failure_reason_summary, |col, reason| {
                            col.child(
                                div()
                                    .w_full()
                                    .pl(px(22.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(theme.bad_ink)
                                    .child(reason),
                            )
                        }),
                )
                .when_some(hover_actions, |row, actions| row.child(actions)),
        )
        .when(!linked_threads.is_empty(), |card| {
            card.child(
                div()
                    .ml(px(16.))
                    .pl(px(8.))
                    .border_l_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(linked_threads.into_iter().enumerate().map(|(tidx, lt)| {
                        let open_host = lt.host_id.clone();
                        let open_tid = lt.thread_id.clone();
                        let open_sw = lt.shared_workspace_id.clone();
                        let ctx_ref = workbench_core::model::ThreadReference::remote(
                            lt.host_id.clone(),
                            lt.thread_id.clone(),
                            lt.title.clone(),
                            lt.harness,
                        );
                        let is_sel = lt.is_selected;
                        let is_run = lt.state.is_running();
                        div()
                            .id(SharedString::from(format!(
                                "remote-sched-thread-{row_idx}-{tidx}-{}",
                                lt.thread_id
                            )))
                            .w_full()
                            .min_h(px(28.))
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.))
                            .bg(if is_sel {
                                theme.active
                            } else {
                                theme.panel.opacity(0.0)
                            })
                            .hover(|s| s.bg(theme.hover))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    this.open_thread_context_menu(
                                        ctx_ref.clone(),
                                        event.position,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_remote_thread(
                                    open_host.clone(),
                                    open_tid.clone(),
                                    Some(open_sw.clone()),
                                    window,
                                    cx,
                                );
                            }))
                            .child(render_harness_icon(
                                theme,
                                SidebarHarnessIcon::from_harness_and_model(lt.harness, None),
                                13.0,
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .font_weight(if is_sel {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::NORMAL
                                    })
                                    .text_color(if is_sel {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(lt.title),
                            )
                            .child(if is_run {
                                render_doing_glint(theme, false)
                            } else {
                                div()
                                    .flex_shrink_0()
                                    .font(theme.fonts.mono_font.clone())
                                    .font_features(theme.tabular_nums())
                                    .text_size(font_px)
                                    .text_color(theme.text_faint)
                                    .whitespace_nowrap()
                                    .child(lt.updated_label)
                                    .into_any_element()
                            })
                    })),
            )
        })
        .into_any_element()
}

fn render_scheduled_task_row(
    theme: &GpuiTheme,
    vm: ScheduledTaskRowViewModel,
    on_bad_fg: gpui::Hsla,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let font_px = px(vm.font_size_px.max(MIN_FONT_SIZE_DIP));
    let task_id_open = vm.task_id.clone();
    let task_id_run = vm.task_id.clone();
    let task_id_edit = vm.task_id.clone();
    let task_id_toggle = vm.task_id.clone();
    let task_id_delete = vm.task_id.clone();
    let next_enabled = !vm.enabled;
    let show_failure_alert = vm.show_failure_alert;
    let group_name = SharedString::from(format!("sched-row-grp-{}", vm.task_id));
    let harness_icon = SidebarHarnessIcon::from_harness_and_model(vm.harness, None);
    let hover_bg = if vm.show_failure_alert {
        theme.bad.opacity(0.22)
    } else if vm.is_selected {
        theme.raised
    } else {
        theme.hover
    };

    let mut tooltip = format!(
        "{} · {}\n周期：{} · {}\n调度同步：{}",
        vm.name,
        harness_icon.label(),
        vm.schedule_summary,
        vm.trailing_next_run_label,
        vm.os_sync_label,
    );
    if let Some(ref err) = vm.failure_reason_summary {
        tooltip.push_str(&format!("\n最近失败原因：{err}"));
    }

    let hover_actions = div()
        .absolute()
        .right(px(4.))
        .top(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .px(px(3.))
        .py(px(2.))
        .rounded(px(5.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_xs.clone())
        .opacity(0.)
        .group_hover(group_name.clone(), |s| s.opacity(1.))
        .child(
            div()
                .id(SharedString::from(format!("btn-sched-run-{}", vm.task_id)))
                .size(px(22.))
                .rounded(px(4.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.hover))
                .tooltip(move |window, cx| {
                    Tooltip::new(if show_failure_alert {
                        "立即重试执行"
                    } else {
                        "立即运行一次"
                    })
                    .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.run_scheduled_task_now(task_id_run.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(
                    svg()
                        .path(if vm.show_failure_alert {
                            IconName::RotateCcw.path()
                        } else {
                            IconName::Zap.path()
                        })
                        .size(px(13.))
                        .text_color(if vm.show_failure_alert {
                            theme.bad
                        } else {
                            theme.text_muted
                        }),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!("btn-sched-edit-{}", vm.task_id)))
                .size(px(22.))
                .rounded(px(4.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.hover))
                .tooltip(|window, cx| Tooltip::new("编辑定时任务").build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_edit_scheduled_task_modal(task_id_edit.clone(), window, cx);
                    cx.stop_propagation();
                }))
                .child(
                    svg()
                        .path(IconName::Pencil.path())
                        .size(px(12.))
                        .text_color(theme.text_muted),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "btn-sched-toggle-{}",
                    vm.task_id
                )))
                .size(px(22.))
                .rounded(px(4.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.hover))
                .tooltip(move |window, cx| {
                    Tooltip::new(if next_enabled {
                        "恢复定时调度"
                    } else {
                        "暂停定时调度"
                    })
                    .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_scheduled_task_enabled(task_id_toggle.clone(), next_enabled, cx);
                    cx.stop_propagation();
                }))
                .child(
                    svg()
                        .path(if vm.enabled {
                            IconName::TimerOff.path()
                        } else {
                            IconName::Clock.path()
                        })
                        .size(px(12.))
                        .text_color(theme.text_muted),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!("btn-sched-del-{}", vm.task_id)))
                .size(px(22.))
                .rounded(px(4.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(|s| s.bg(theme.bad.opacity(0.2)))
                .tooltip(|window, cx| {
                    Tooltip::new("删除定时任务并移除系统计划任务").build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.delete_scheduled_task(task_id_delete.clone(), cx);
                    cx.stop_propagation();
                }))
                .child(
                    svg()
                        .path(IconName::X.path())
                        .size(px(12.))
                        .text_color(theme.bad),
                ),
        );

    div()
        .id(SharedString::from(format!("scheduled-task-row-{}", vm.task_id)))
        .group(group_name)
        .relative()
        .w_full()
        .rounded(px(7.))
        .overflow_hidden()
        .cursor_pointer()
        .border_1()
        .border_color(if vm.show_failure_alert {
            theme.bad.opacity(0.70)
        } else if vm.is_selected {
            theme.line_strong
        } else {
            theme.panel.opacity(0.0)
        })
        .bg(if vm.show_failure_alert {
            theme.bad.opacity(0.14)
        } else if vm.is_selected {
            theme.active
        } else {
            theme.panel.opacity(0.0)
        })
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.open_scheduled_task_entry(task_id_open.clone(), window, cx);
        }))
        .flex()
        .flex_row()
        .items_stretch()
        // Strong vivid left error accent bar when latest run failed
        .when(vm.show_failure_alert, |row| {
            row.child(div().w(px(4.)).flex_shrink_0().bg(theme.bad))
        })
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .pl(px(8.))
                .pr(px(8.))
                .py(px(6.))
                .flex()
                .flex_col()
                .gap(px(4.))
                // Line 1: icon + task name + (failure badge OR restrained next-run time)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(if vm.show_failure_alert {
                            svg()
                                .path(IconName::CircleAlert.path())
                                .size(px(16.))
                                .text_color(theme.bad)
                                .flex_shrink_0()
                                .into_any_element()
                        } else {
                            render_harness_icon(theme, harness_icon, 15.0)
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(font_px)
                                .font_weight(if vm.title_bold {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(if vm.show_failure_alert {
                                    theme.text
                                } else if !vm.enabled {
                                    theme.text_faint
                                } else {
                                    theme.text
                                })
                                .child(vm.name),
                        )
                        .child(if let Some(fail_badge) = vm.failure_badge_label {
                            div()
                                .flex_shrink_0()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(theme.r_chip)
                                .bg(theme.bad)
                                .text_size(font_px)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(on_bad_fg)
                                .whitespace_nowrap()
                                .child(fail_badge)
                                .into_any_element()
                        } else if vm.is_running {
                            div()
                                .flex_shrink_0()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .child(render_doing_glint(theme, false))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(theme.good_ink)
                                        .whitespace_nowrap()
                                        .child("运行中"),
                                )
                                .into_any_element()
                        } else if vm.os_sync_state == OsSyncState::Error {
                            div()
                                .flex_shrink_0()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(theme.r_chip)
                                .bg(theme.bad.opacity(0.18))
                                .border_1()
                                .border_color(theme.bad.opacity(0.65))
                                .text_size(font_px)
                                .text_color(theme.bad_ink)
                                .whitespace_nowrap()
                                .child("同步异常")
                                .into_any_element()
                        } else {
                            // Normal / healthy / paused: completely silent, restrained next-run time only (>= 15px)
                            div()
                                .flex_shrink_0()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(font_px)
                                .text_color(theme.text_muted)
                                .whitespace_nowrap()
                                .child(vm.trailing_next_run_label)
                                .into_any_element()
                        }),
                )
                // Line 2 (failure state only): explicit recent failure reason summary
                .when_some(vm.failure_reason_summary, |col, reason| {
                    col.child(
                        div()
                            .w_full()
                            .pl(px(22.))
                            .truncate()
                            .text_size(font_px)
                            .text_color(theme.bad_ink)
                            .child(reason),
                    )
                }),
        )
        .child(hover_actions)
        .into_any_element()
}

/// Renders the session-top scheduled task status / strong failure alert banner with clickable
/// recent run history (`WO-159`).
pub fn render_scheduled_task_session_banner(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    active_thread_id: &str,
    cx: &mut Context<WorkbenchShell>,
) -> Option<AnyElement> {
    let task = store.scheduled_task_for_thread(active_thread_id)?;
    let runs = store.scheduled_runs_for_task(&task.id);
    let now_ms = unix_epoch_ms();
    let tz = local_tz_offset_minutes_at(now_ms);
    let vm = build_scheduled_task_banner_view_model(task, runs, active_thread_id, now_ms, tz);
    let font_px = px(theme.typo.ui_size.max(MIN_FONT_SIZE_DIP));
    let on_bad_fg = gpui::Hsla::from(rgb(theme.palette.on_signal_fg(theme.palette.bad)));
    let task_id_retry = vm.task_id.clone();
    let task_id_edit = vm.task_id.clone();

    let runs_strip = (!vm.recent_runs.is_empty()).then(|| {
        div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .text_size(font_px)
                    .text_color(theme.text_muted)
                    .child("最近运行："),
            )
            .children(vm.recent_runs.iter().enumerate().map(|(idx, run)| {
                let is_viewing = run.thread_id.as_deref() == Some(vm.active_thread_id.as_str());
                let is_fail = run.status == ScheduledRunStatus::Failed;
                let label = format!("#{} {}", idx + 1, run.status.label_zh());
                let tid_opt = run.thread_id.clone();
                let run_tip = match run.error_summary.as_deref() {
                    Some(err) if is_fail => format!("{} · 失败原因：{err}", run.run_id),
                    _ => format!("{} · {}", run.run_id, run.status.label_zh()),
                };
                div()
                    .id(SharedString::from(format!("sched-run-pill-{}", run.run_id)))
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(theme.r_chip)
                    .border_1()
                    .border_color(if is_fail {
                        theme.bad.opacity(0.75)
                    } else if is_viewing {
                        theme.brand
                    } else {
                        theme.line
                    })
                    .bg(if is_fail {
                        theme.bad.opacity(if is_viewing { 0.28 } else { 0.16 })
                    } else if is_viewing {
                        theme.active
                    } else {
                        theme.panel
                    })
                    .text_size(font_px)
                    .font_weight(if is_viewing || is_fail {
                        gpui::FontWeight::SEMIBOLD
                    } else {
                        gpui::FontWeight::NORMAL
                    })
                    .text_color(if is_fail {
                        theme.bad_ink
                    } else {
                        theme.text
                    })
                    .when_some(tid_opt, |pill, tid| {
                        pill.cursor_pointer()
                            .hover(|s| s.opacity(0.88))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_scheduled_task_run_thread(tid.clone(), window, cx);
                            }))
                    })
                    .tooltip(move |window, cx| Tooltip::new(run_tip.clone()).build(window, cx))
                    .child(label)
            }))
    });

    if vm.is_failure_alert {
        let headline = vm
            .failure_headline
            .unwrap_or_else(|| format!("定时任务执行失败 · {}", vm.task_name));
        let reason = vm
            .failure_reason
            .unwrap_or_else(|| "最近一次执行失败，请检查下方会话日志".to_string());
        return Some(
            div()
                .id("scheduled-task-failure-banner")
                .w_full()
                .flex_shrink_0()
                .bg(theme.bad.opacity(0.15))
                .border_b_1()
                .border_color(theme.bad.opacity(0.70))
                .flex()
                .flex_row()
                .items_stretch()
                .child(div().w(px(4.)).flex_shrink_0().bg(theme.bad))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .px(px(14.))
                        .py(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    svg()
                                        .path(IconName::CircleAlert.path())
                                        .size(px(18.))
                                        .text_color(theme.bad)
                                        .flex_shrink_0(),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate()
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(theme.bad_ink)
                                        .child(headline),
                                )
                                .child(
                                    div()
                                        .id("btn-sched-banner-retry")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(theme.r_control)
                                        .bg(theme.bad)
                                        .cursor_pointer()
                                        .hover(|s| s.opacity(0.9))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(on_bad_fg)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.run_scheduled_task_now(task_id_retry.clone(), cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(IconName::RotateCcw.path())
                                                .size(px(14.))
                                                .text_color(on_bad_fg),
                                        )
                                        .child("立即重试"),
                                )
                                .child(
                                    div()
                                        .id("btn-sched-banner-edit-failed")
                                        .px(px(10.))
                                        .py(px(4.))
                                        .rounded(theme.r_control)
                                        .bg(theme.panel)
                                        .border_1()
                                        .border_color(theme.bad.opacity(0.55))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .text_size(font_px)
                                        .text_color(theme.text)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_edit_scheduled_task_modal(
                                                task_id_edit.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("编辑任务"),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(theme.r_control)
                                .bg(theme.panel.opacity(0.85))
                                .border_1()
                                .border_color(theme.bad.opacity(0.45))
                                .text_size(font_px)
                                .text_color(theme.text)
                                .child(format!("最近失败原因：{reason}")),
                        )
                        .children(runs_strip),
                )
                .into_any_element(),
        );
    }

    Some(
        div()
            .id("scheduled-task-session-strip")
            .w_full()
            .flex_shrink_0()
            .px(px(14.))
            .py(px(8.))
            .bg(theme.inset)
            .border_b_1()
            .border_color(theme.line)
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        svg()
                            .path(IconName::Clock.path())
                            .size(px(15.))
                            .text_color(theme.text_muted)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .text_size(font_px)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child(vm.task_name),
                    )
                    .child(
                        div()
                            .text_size(font_px)
                            .text_color(theme.text_muted)
                            .child(format!("{} · {}", vm.schedule_summary, vm.next_run_label)),
                    )
                    .child({
                        let sync_tip = match vm.os_sync_error.as_deref() {
                            Some(err) if vm.os_sync_is_error => {
                                format!("{} · 同步失败：{err}", vm.os_backend_label)
                            }
                            _ => format!("{} · {}", vm.os_backend_label, vm.os_sync_label),
                        };
                        div()
                            .id("sched-banner-os-sync-chip")
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(theme.r_chip)
                            .bg(if vm.os_sync_is_error {
                                theme.bad.opacity(0.18)
                            } else {
                                theme.panel
                            })
                            .border_1()
                            .border_color(if vm.os_sync_is_error {
                                theme.bad
                            } else {
                                theme.line
                            })
                            .text_size(font_px)
                            .text_color(if vm.os_sync_is_error {
                                theme.bad_ink
                            } else {
                                theme.text_muted
                            })
                            .tooltip(move |window, cx| {
                                Tooltip::new(sync_tip.clone()).build(window, cx)
                            })
                            .child(vm.os_sync_label)
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("btn-sched-banner-run")
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .text_size(font_px)
                            .text_color(theme.text)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.run_scheduled_task_now(task_id_retry.clone(), cx);
                            }))
                            .child("立即运行"),
                    )
                    .child(
                        div()
                            .id("btn-sched-banner-edit")
                            .px(px(10.))
                            .py(px(3.))
                            .rounded(theme.r_control)
                            .bg(theme.panel)
                            .border_1()
                            .border_color(theme.line)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .text_size(font_px)
                            .text_color(theme.text)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_edit_scheduled_task_modal(
                                    task_id_edit.clone(),
                                    window,
                                    cx,
                                );
                            }))
                            .child("编辑"),
                    ),
            )
            .children(runs_strip)
            .into_any_element(),
    )
}

/// Props bundled for rendering the Codex-minimal adaptive scheduled-task modal (`WO-224`).
pub struct ScheduledTaskModalProps<'a> {
    pub store: &'a WorkbenchStore,
    pub state: &'a ScheduledTaskModalState,
    pub prompt_textarea: &'a Entity<TextareaState>,
    pub name_input: &'a Entity<InputState>,
    pub time_input: &'a Entity<InputState>,
    pub interval_input: &'a Entity<InputState>,
    pub date_input: &'a Entity<InputState>,
    pub cron_input: &'a Entity<InputState>,
    pub ws_search_input: &'a Entity<InputState>,
    pub viewport_w: f32,
    pub viewport_h: f32,
}

fn engine_dot_color(theme: &GpuiTheme, harness: HarnessKind) -> gpui::Hsla {
    match harness {
        HarnessKind::Agy => theme.signal_running,
        HarnessKind::Codex => theme.good,
        HarnessKind::Pi => theme.brand,
        HarnessKind::OpenCode => theme.category_color(workbench_core::theme::ToolCategory::Read),
        HarnessKind::QwenCode => theme.category_color(workbench_core::theme::ToolCategory::Agent),
        HarnessKind::Kilo => theme.category_color(workbench_core::theme::ToolCategory::Edit),
        HarnessKind::Omp => theme.category_color(workbench_core::theme::ToolCategory::Web),
        HarnessKind::Cline => theme.signal_pending,
    }
}

fn render_codex_switch(
    id: impl Into<SharedString>,
    checked: bool,
    theme: &GpuiTheme,
    on_toggle: impl Fn(&mut WorkbenchShell, &gpui::ClickEvent, &mut gpui::Window, &mut Context<WorkbenchShell>)
        + 'static,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let track_bg = if checked { theme.ink } else { theme.active };
    let thumb_bg = if checked {
        theme.ink_fg
    } else {
        theme.text_muted
    };
    div()
        .id(id.into())
        .w(px(38.))
        .h(px(22.))
        .rounded_full()
        .flex_shrink_0()
        .p(px(3.))
        .bg(track_bg)
        .border_1()
        .border_color(if checked {
            theme.ink.opacity(0.0)
        } else {
            theme.line_strong
        })
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .when(checked, |s| s.justify_end())
        .when(!checked, |s| s.justify_start())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(on_toggle))
        .child(
            div()
                .size(px(14.))
                .rounded_full()
                .bg(thumb_bg)
                .shadow(theme.sh_xs.clone()),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_picker_option_row(
    id: impl Into<SharedString>,
    theme: &GpuiTheme,
    font_px: gpui::Pixels,
    label: String,
    subtitle: Option<String>,
    subtitle_tone: Option<gpui::Hsla>,
    dot_color: Option<gpui::Hsla>,
    tag: Option<&'static str>,
    selected: bool,
    on_click: impl Fn(&mut WorkbenchShell, &gpui::ClickEvent, &mut gpui::Window, &mut Context<WorkbenchShell>)
        + 'static,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    div()
        .id(id.into())
        .w_full()
        .px(px(10.))
        .py(px(7.))
        .rounded(theme.r_control)
        .cursor_pointer()
        .bg(if selected {
            theme.active
        } else {
            theme.panel.opacity(0.0)
        })
        .hover(|s| s.bg(theme.hover))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .on_click(cx.listener(on_click))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.))
                        .when_some(dot_color, |row, color| {
                            row.child(
                                div()
                                    .size(px(7.))
                                    .rounded_full()
                                    .bg(color)
                                    .flex_shrink_0(),
                            )
                        })
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(font_px)
                                .font_weight(if selected {
                                    gpui::FontWeight::MEDIUM
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .text_color(theme.text)
                                .child(label),
                        )
                        .when_some(tag, |row, tag_text| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(font_px)
                                    .text_color(theme.text_ghost)
                                    .child(tag_text),
                            )
                        }),
                )
                .when_some(subtitle, |col, sub| {
                    col.child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(font_px)
                            .text_color(subtitle_tone.unwrap_or(theme.text_ghost))
                            .child(sub),
                    )
                }),
        )
        .when(selected, |row| {
            row.child(
                svg()
                    .path(IconName::Check.path())
                    .size(px(14.))
                    .text_color(theme.text)
                    .flex_shrink_0(),
            )
        })
        .into_any_element()
}

fn render_inline_picker_shell(
    id: impl Into<SharedString>,
    theme: &GpuiTheme,
    max_h_px: Option<f32>,
    inner: gpui::Div,
) -> AnyElement {
    let mut box_el = div()
        .id(id.into())
        .w_full()
        .flex_shrink_0()
        .border_t_1()
        .border_color(theme.line_subtle)
        .bg(theme.inset.opacity(0.72))
        .px(px(8.))
        .py(px(6.));
    if let Some(mh) = max_h_px {
        box_el = box_el.max_h(px(mh)).overflow_y_scroll();
    }
    box_el.child(inner).into_any_element()
}

fn sorted_workspaces_for_picker<'a>(
    store: &'a WorkbenchStore,
    search_query: &str,
) -> Vec<(&'a WorkspaceProject, bool)> {
    let q = search_query.trim().to_lowercase();
    let active_ws = store.active_workspace_id.as_str();
    let mut items: Vec<(&WorkspaceProject, bool)> = store
        .workspaces
        .iter()
        .filter(|w| {
            q.is_empty()
                || w.name.to_lowercase().contains(&q)
                || w.path.to_lowercase().contains(&q)
        })
        .map(|w| (w, !active_ws.is_empty() && w.id == active_ws))
        .collect();
    items.sort_by_key(|(_, is_current)| !*is_current);
    items
}

#[allow(clippy::too_many_arguments)]
fn render_model_catalog_list(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    selected_harness: HarnessKind,
    selected_model_id: Option<&str>,
    font_px: gpui::Pixels,
    id_prefix: &'static str,
    on_pick: impl Fn(HarnessKind, Option<String>, &mut WorkbenchShell, &mut Context<WorkbenchShell>)
        + Clone
        + 'static,
    cx: &mut Context<WorkbenchShell>,
) -> gpui::Div {
    let mut col = div().w_full().flex().flex_col().gap(px(2.));
    for harness in [
        HarnessKind::Agy,
        HarnessKind::Codex,
        HarnessKind::Pi,
        HarnessKind::OpenCode,
        HarnessKind::QwenCode,
        HarnessKind::Kilo,
        HarnessKind::Omp,
        HarnessKind::Cline,
    ] {
        let dot = engine_dot_color(theme, harness);
        col = col.child(
            div()
                .px(px(10.))
                .pt(px(6.))
                .pb(px(2.))
                .text_size(font_px)
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text_ghost)
                .child(display_harness_name(harness)),
        );
        let default_selected = selected_harness == harness && selected_model_id.is_none();
        let on_pick_default = on_pick.clone();
        col = col.child(render_picker_option_row(
            format!("{id_prefix}-{}-default", harness.code()),
            theme,
            font_px,
            "跟随引擎默认".to_string(),
            None,
            None,
            Some(dot),
            None,
            default_selected,
            move |this, _, _, cx| on_pick_default(harness, None, this, cx),
            cx,
        ));

        let models: Vec<ModelOption> = store.models_for_harness(harness);
        // Preserve any saved model_id that is not currently present in the runtime catalog.
        if selected_harness == harness
            && let Some(saved_id) = selected_model_id.filter(|id| {
                !id.trim().is_empty() && !models.iter().any(|m| m.id.eq_ignore_ascii_case(id))
            })
        {
            let saved_owned = saved_id.to_string();
            let on_pick_saved = on_pick.clone();
            col = col.child(render_picker_option_row(
                format!("{id_prefix}-{}-saved", harness.code()),
                theme,
                font_px,
                saved_owned.clone(),
                Some("已保存模型".to_string()),
                None,
                Some(dot),
                None,
                true,
                move |this, _, _, cx| on_pick_saved(harness, Some(saved_owned.clone()), this, cx),
                cx,
            ));
        }

        for (idx, model) in models.into_iter().enumerate() {
            let is_sel = selected_harness == harness
                && selected_model_id.is_some_and(|id| id.eq_ignore_ascii_case(&model.id));
            let mid = model.id.clone();
            let on_pick_m = on_pick.clone();
            col = col.child(render_picker_option_row(
                format!("{id_prefix}-{}-{idx}", harness.code()),
                theme,
                font_px,
                model.label,
                None,
                None,
                Some(dot),
                None,
                is_sel,
                move |this, _, _, cx| on_pick_m(harness, Some(mid.clone()), this, cx),
                cx,
            ));
        }
    }
    col
}

fn render_fallback_editor(
    theme: &GpuiTheme,
    store: &WorkbenchStore,
    state: &ScheduledTaskModalState,
    layout: &ScheduledTaskModalLayout,
    font_px: gpui::Pixels,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let mut panel = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(10.))
        .p(px(6.))
        // Header + toggle switch
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(font_px)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("限流或不可用时自动回退"),
                )
                .child(render_codex_switch(
                    "sched-modal-fb-switch",
                    state.fallback_enabled,
                    theme,
                    |this, _, _, cx| {
                        this.toggle_scheduled_task_modal_fallback_enabled(cx);
                        cx.stop_propagation();
                    },
                    cx,
                )),
        );

    if state.fallback_enabled {
        for (idx, fb) in state.fallback_models.iter().enumerate() {
            let fb_harness = fb.harness;
            let fb_model = fb.model_id.clone();
            let fb_thinking = fb.thinking_level;
            let can_remove = state.fallback_models.len() > 1;
            let model_picker_open = state.fallback_model_picker_slot == Some(idx);
            let allowed_thinking =
                store.available_thinking_levels_for_model(fb_harness, fb_model.as_deref());
            let models_for_h = store.models_for_harness(fb_harness);

            let mut entry_card = div()
                .w_full()
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.panel)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_col()
                .gap(px(8.))
                // Entry header
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(font_px)
                                .text_color(theme.text_muted)
                                .child(format!("备选 {}", idx + 1)),
                        )
                        .when(can_remove, |hdr| {
                            hdr.child(
                                div()
                                    .id(SharedString::from(format!("sched-fb-rm-{idx}")))
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover).text_color(theme.bad))
                                    .text_size(font_px)
                                    .text_color(theme.text_faint)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_scheduled_task_modal_fallback(idx, cx);
                                        cx.stop_propagation();
                                    }))
                                    .child("移除"),
                            )
                        }),
                )
                // Engine selector chips
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(
                            [
                                HarnessKind::Agy,
                                HarnessKind::Codex,
                                HarnessKind::Pi,
                                HarnessKind::OpenCode,
                                HarnessKind::QwenCode,
                                HarnessKind::Kilo,
                                HarnessKind::Omp,
                                HarnessKind::Cline,
                            ]
                            .into_iter()
                            .map(
                            |h| {
                                let selected = h == fb_harness;
                                div()
                                    .id(SharedString::from(format!(
                                        "sched-fb-{idx}-h-{}",
                                        h.code()
                                    )))
                                    .px(px(10.))
                                    .py(px(3.))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(if selected {
                                        theme.ink.opacity(0.0)
                                    } else {
                                        theme.line
                                    })
                                    .bg(if selected {
                                        theme.ink
                                    } else {
                                        theme.floating
                                    })
                                    .text_size(font_px)
                                    .text_color(if selected {
                                        theme.ink_fg
                                    } else {
                                        theme.text_muted
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_scheduled_task_modal_fallback_harness(idx, h, cx);
                                        cx.stop_propagation();
                                    }))
                                    .child(display_harness_name(h))
                            },
                        )),
                )
                // Model row trigger
                .child(
                    div()
                        .id(SharedString::from(format!("sched-fb-{idx}-model-trigger")))
                        .w_full()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(theme.r_control)
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.line)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_scheduled_task_modal_fallback_model_picker(idx, cx);
                            cx.stop_propagation();
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(font_px)
                                .text_color(theme.text)
                                .child(short_model_display(store, fb_harness, fb_model.as_deref())),
                        )
                        .child(
                            svg()
                                .path(if model_picker_open {
                                    IconName::ChevronUp.path()
                                } else {
                                    IconName::ChevronDown.path()
                                })
                                .size(px(14.))
                                .text_color(theme.text_faint)
                                .flex_shrink_0(),
                        ),
                );

            if model_picker_open {
                let mut m_list = div().w_full().flex().flex_col().gap(px(2.));
                m_list = m_list.child(render_picker_option_row(
                    format!("sched-fb-{idx}-m-default"),
                    theme,
                    font_px,
                    "跟随引擎默认".to_string(),
                    None,
                    None,
                    Some(engine_dot_color(theme, fb_harness)),
                    None,
                    fb_model.is_none(),
                    move |this, _, _, cx| {
                        this.set_scheduled_task_modal_fallback_model(idx, fb_harness, None, cx);
                        cx.stop_propagation();
                    },
                    cx,
                ));
                if let Some(ref saved_id) = fb_model
                    && !models_for_h
                        .iter()
                        .any(|m| m.id.eq_ignore_ascii_case(saved_id))
                {
                    let saved_owned = saved_id.clone();
                    m_list = m_list.child(render_picker_option_row(
                        format!("sched-fb-{idx}-m-saved"),
                        theme,
                        font_px,
                        saved_owned.clone(),
                        Some("已保存模型".to_string()),
                        None,
                        Some(engine_dot_color(theme, fb_harness)),
                        None,
                        true,
                        move |this, _, _, cx| {
                            this.set_scheduled_task_modal_fallback_model(
                                idx,
                                fb_harness,
                                Some(saved_owned.clone()),
                                cx,
                            );
                            cx.stop_propagation();
                        },
                        cx,
                    ));
                }
                for (mi, model) in models_for_h.into_iter().enumerate() {
                    let selected = fb_model
                        .as_deref()
                        .is_some_and(|id| id.eq_ignore_ascii_case(&model.id));
                    let mid = model.id.clone();
                    m_list = m_list.child(render_picker_option_row(
                        format!("sched-fb-{idx}-m-{mi}"),
                        theme,
                        font_px,
                        model.label,
                        None,
                        None,
                        Some(engine_dot_color(theme, fb_harness)),
                        None,
                        selected,
                        move |this, _, _, cx| {
                            this.set_scheduled_task_modal_fallback_model(
                                idx,
                                fb_harness,
                                Some(mid.clone()),
                                cx,
                            );
                            cx.stop_propagation();
                        },
                        cx,
                    ));
                }
                entry_card = entry_card.child(
                    div()
                        .id(SharedString::from(format!("sched-fb-{idx}-m-scroll")))
                        .w_full()
                        .max_h(px((layout.picker_max_h * 0.72).clamp(110.0, 180.0)))
                        .overflow_y_scroll()
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_subtle)
                        .p(px(4.))
                        .child(m_list),
                );
            }

            // Thinking level selector strip for this fallback entry
            entry_card = entry_card.child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .id(SharedString::from(format!("sched-fb-{idx}-th-none")))
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .border_1()
                            .border_color(if fb_thinking.is_none() {
                                theme.line_strong
                            } else {
                                theme.line
                            })
                            .bg(if fb_thinking.is_none() {
                                theme.active
                            } else {
                                theme.floating
                            })
                            .text_size(font_px)
                            .text_color(if fb_thinking.is_none() {
                                theme.text
                            } else {
                                theme.text_muted
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_scheduled_task_modal_fallback_thinking(idx, None, cx);
                                cx.stop_propagation();
                            }))
                            .child("默认强度"),
                    )
                    .children(allowed_thinking.into_iter().map(|lvl| {
                        let selected = fb_thinking == Some(lvl);
                        div()
                            .id(SharedString::from(format!(
                                "sched-fb-{idx}-th-{}",
                                lvl.code()
                            )))
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .border_1()
                            .border_color(if selected {
                                theme.line_strong
                            } else {
                                theme.line
                            })
                            .bg(if selected {
                                theme.active
                            } else {
                                theme.floating
                            })
                            .text_size(font_px)
                            .text_color(if selected {
                                theme.text
                            } else {
                                theme.text_muted
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_scheduled_task_modal_fallback_thinking(
                                    idx,
                                    Some(lvl),
                                    cx,
                                );
                                cx.stop_propagation();
                            }))
                            .child(lvl.label())
                    })),
            );

            panel = panel.child(entry_card);
        }

        if state.fallback_models.len() < MAX_SCHEDULE_FALLBACK_TARGETS {
            panel = panel.child(
                div()
                    .id("sched-modal-fb-add")
                    .w_full()
                    .py(px(6.))
                    .rounded(theme.r_control)
                    .border_1()
                    .border_color(theme.line_strong)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover).text_color(theme.text))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(5.))
                    .text_size(font_px)
                    .text_color(theme.text_muted)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.add_scheduled_task_modal_fallback(cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        svg()
                            .path(IconName::Plus.path())
                            .size(px(13.))
                            .text_color(theme.text_muted),
                    )
                    .child("添加第二备选"),
            );
        }

        // Trigger conditions multi-select pills
        panel = panel.child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(font_px)
                        .text_color(theme.text_ghost)
                        .child("触发条件"),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(ScheduledTaskFallbackTrigger::ALL.into_iter().map(|trig| {
                            let active = state.fallback_triggers.contains(&trig);
                            div()
                                .id(SharedString::from(format!(
                                    "sched-fb-trig-{}",
                                    trig.code()
                                )))
                                .px(px(9.))
                                .py(px(3.))
                                .rounded_full()
                                .cursor_pointer()
                                .border_1()
                                .border_color(if active {
                                    theme.line_strong
                                } else {
                                    theme.line
                                })
                                .bg(if active {
                                    theme.active
                                } else {
                                    theme.panel
                                })
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .text_size(font_px)
                                .text_color(if active {
                                    theme.text
                                } else {
                                    theme.text_faint
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_scheduled_task_modal_fallback_trigger(trig, cx);
                                    cx.stop_propagation();
                                }))
                                .when(active, |pill| {
                                    pill.child(
                                        svg()
                                            .path(IconName::Check.path())
                                            .size(px(12.))
                                            .text_color(theme.text),
                                    )
                                })
                                .child(trig.label_zh())
                        })),
                ),
        );
    } else {
        panel = panel.child(
            div()
                .w_full()
                .text_size(font_px)
                .text_color(theme.text_ghost)
                .child("开启后可在主模型限流 (429)、配额耗尽、服务不可用或启动超时时按序切换至备选模型。"),
        );
    }

    render_inline_picker_shell("sched-picker-fallback", theme, None, panel)
}

fn render_inline_confirm_sheet(
    theme: &GpuiTheme,
    kind: ScheduledTaskConfirmKind,
    font_px: gpui::Pixels,
    title_font_px: gpui::Pixels,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let (title, desc, cancel_label, ok_label, is_danger) = match kind {
        ScheduledTaskConfirmKind::DiscardChanges => (
            "放弃未保存的更改？",
            "当前表单内容尚未保存，关闭后将丢失本次编辑。",
            "继续编辑",
            "放弃",
            false,
        ),
        ScheduledTaskConfirmKind::FullAutoPermission => (
            "确认启用「完全自动」权限？",
            "定时任务在无人值守运行时将跳过全部文件修改与命令执行确认，请确保提示词边界可控。",
            "取消",
            "确认启用",
            true,
        ),
        ScheduledTaskConfirmKind::RunOnce => (
            "按已保存版本运行一次？",
            "将立即创建一条独立会话执行此定时任务，并消耗模型配额。",
            "取消",
            "确认运行",
            false,
        ),
        ScheduledTaskConfirmKind::DeleteTask => (
            "删除此定时任务？",
            "将移除定时规则与调度记录；此前已生成的历史会话仍会保留。",
            "取消",
            "确认删除",
            true,
        ),
    };
    let on_bad_fg = gpui::Hsla::from(rgb(theme.palette.on_signal_fg(theme.palette.bad)));

    div()
        .id("sched-modal-confirm-scrim")
        .absolute()
        .inset_0()
        .occlude()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .p(px(20.))
        .on_click(cx.listener(|this, _, _, cx| {
            this.cancel_scheduled_task_modal_confirm(cx);
            cx.stop_propagation();
        }))
        .child(
            div()
                .id("sched-modal-confirm-sheet")
                .w_full()
                .max_w(px(344.))
                .rounded(theme.r_dock)
                .bg(theme.raised)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_floating.clone())
                .p(px(20.))
                .on_click(|_, _, cx| cx.stop_propagation())
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(title_font_px)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(font_px)
                        .text_color(theme.text_muted)
                        .child(desc),
                )
                .child(
                    div()
                        .pt(px(6.))
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("btn-sched-confirm-cancel")
                                .h(px(36.))
                                .px(px(16.))
                                .rounded_full()
                                .bg(theme.hover)
                                .hover(|s| s.bg(theme.active))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(font_px)
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_scheduled_task_modal_confirm(cx);
                                    cx.stop_propagation();
                                }))
                                .child(cancel_label),
                        )
                        .child(
                            div()
                                .id("btn-sched-confirm-ok")
                                .h(px(36.))
                                .px(px(18.))
                                .rounded_full()
                                .bg(if is_danger { theme.bad } else { theme.ink })
                                .hover(|s| s.opacity(0.9))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(font_px)
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if is_danger { on_bad_fg } else { theme.ink_fg })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_scheduled_task_modal_action(cx);
                                    cx.stop_propagation();
                                }))
                                .child(ok_label),
                        ),
                ),
        )
        .into_any_element()
}

/// Renders the root-level Codex-minimal adaptive modal for creating or editing a system-level
/// scheduled task (`WO-224`).
pub fn render_scheduled_task_modal(
    theme: &GpuiTheme,
    props: ScheduledTaskModalProps<'_>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let store = props.store;
    let state = props.state;
    let layout = compute_scheduled_task_modal_layout(
        props.viewport_w,
        props.viewport_h,
        theme.typo.ui_size,
    );
    let font_px = px(layout.font_size_px);
    let title_font_px = px(layout.title_font_size_px);
    let now_ms = unix_epoch_ms();
    let tz = local_tz_offset_minutes_at(now_ms);

    let prompt_val = props.prompt_textarea.read(cx).value().to_string();
    let custom_name_val = props.name_input.read(cx).value().to_string();
    let ws_search_val = props.ws_search_input.read(cx).value().to_string();

    let eval = state.evaluate_schedule(now_ms, tz);
    let sched_valid = eval.spec.is_ok();
    let is_editing = state.editing_task_id.is_some();
    let is_dirty = state.is_dirty(&prompt_val, &custom_name_val);
    let can_submit = !prompt_val.trim().is_empty() && sched_valid && !state.saving;

    let tz_label = format_tz_display_label(tz);
    let time_display = parse_and_normalize_hh_mm(&state.time_draft)
        .map(|(_, _, norm)| format!("{tz_label} {norm}"))
        .unwrap_or_else(|_| format!("{tz_label} {}", state.time_draft.trim()));

    let adv_summary = state.collapsed_advanced_summary(store);
    let ws_display = workspace_display_name(store, &state.workspace_id);
    let model_display = full_model_display(store, state.harness, state.model_id.as_deref());
    let thinking_display = state
        .thinking_level
        .map(|l| l.label().to_string())
        .unwrap_or_else(|| "跟随默认".to_string());
    let fallback_display = if !state.fallback_enabled || state.fallback_models.is_empty() {
        "未开启".to_string()
    } else {
        let fb0 = &state.fallback_models[0];
        let base = full_model_display(store, fb0.harness, fb0.model_id.as_deref());
        let with_th = match fb0.thinking_level {
            Some(lvl) => format!("{base} ({})", lvl.label()),
            None => base,
        };
        if state.fallback_models.len() > 1 {
            format!("{with_th} +{}", state.fallback_models.len() - 1)
        } else {
            with_th
        }
    };
    let permission_display = state.permission_display_label();
    let cli_cmd_result = state.try_format_equivalent_cli_command(
        &prompt_val,
        &custom_name_val,
        default_cli_shell_kind(),
        now_ms,
        tz,
    );
    let cli_copy_enabled = cli_cmd_result.is_ok();
    let cli_invalid_hint = cli_cmd_result.as_ref().err().cloned();
    let cli_preview_text = state.cli_preview_open.then(|| match &cli_cmd_result {
        Ok(cmd) => (true, cmd.clone()),
        Err(err) => (false, format!("请先修正调度设置：{err}")),
    });

    let submit_label = if state.saving {
        "保存中…"
    } else if is_editing {
        "保存"
    } else if state.enabled {
        "创建"
    } else {
        "保存为暂停"
    };

    // Quick once-date options
    let plus30_ms = now_ms + 30 * 60_000;
    let (p30_y, p30_m, p30_d, p30_h, p30_min, _, _) = epoch_ms_to_local_parts(plus30_ms, tz);
    let plus60_ms = now_ms + 60 * 60_000;
    let (p60_y, p60_m, p60_d, p60_h, p60_min, _, _) = epoch_ms_to_local_parts(plus60_ms, tz);
    let (ty, tm, td, _, _, _, _) = epoch_ms_to_local_parts(now_ms, tz);
    let today_iso = format!("{ty:04}-{tm:02}-{td:02}");
    let tomorrow_iso = format_tomorrow_local_date(now_ms, tz);
    let once_quick_presets = [
        (
            "plus30",
            "30 分钟后",
            format!("{p30_y:04}-{p30_m:02}-{p30_d:02}"),
            format!("{p30_h:02}:{p30_min:02}"),
        ),
        (
            "plus60",
            "1 小时后",
            format!("{p60_y:04}-{p60_m:02}-{p60_d:02}"),
            format!("{p60_h:02}:{p60_min:02}"),
        ),
        ("tonight", "今晚 22:00", today_iso, "22:00".to_string()),
        ("tomorrow", "明天 09:00", tomorrow_iso, "09:00".to_string()),
    ];

    let allowed_thinking =
        store.available_thinking_levels_for_model(state.harness, state.model_id.as_deref());

    // Build Core Schedule Grouped List Card (`R224-04`: `flex_shrink_0` prevents vertical squishing in short viewports)
    let mut schedule_card = div()
        .id("sched-modal-schedule-card")
        .mt(px(14.))
        .w_full()
        .flex_shrink_0()
        .rounded(theme.r_shell)
        .border_1()
        .border_color(theme.line)
        .overflow_hidden()
        .flex()
        .flex_col();

    // Row 1: Repeat
    let repeat_open = state.active_picker == Some(ScheduledTaskModalPicker::Repeat);
    schedule_card = schedule_card.child(
        div()
            .id("sched-modal-repeat-row")
            .w_full()
            .flex_shrink_0()
            .min_h(px(46.))
            .px(px(16.))
            .cursor_pointer()
            .hover(|s| s.bg(theme.subtle_fill()))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_scheduled_task_modal_picker(ScheduledTaskModalPicker::Repeat, cx);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_size(font_px)
                    .text_color(theme.text)
                    .child("重复"),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .flex_1()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(font_px)
                            .text_color(theme.text_muted)
                            .child(state.schedule_mode.label()),
                    )
                    .child(
                        svg()
                            .path(if repeat_open {
                                IconName::ChevronUp.path()
                            } else {
                                IconName::ChevronDown.path()
                            })
                            .size(px(14.))
                            .text_color(theme.text_faint)
                            .flex_shrink_0(),
                    ),
            ),
    );

    if repeat_open {
        let mut list = div().w_full().flex().flex_col().gap(px(2.));
        for mode in ScheduledTaskModalMode::ALL {
            list = list.child(render_picker_option_row(
                format!("sched-modal-mode-{}", mode.code()),
                theme,
                font_px,
                mode.label().to_string(),
                mode.subtitle().map(str::to_string),
                None,
                None,
                None,
                state.schedule_mode == mode,
                move |this, _, _, cx| {
                    this.set_scheduled_task_modal_mode(mode, cx);
                    cx.stop_propagation();
                },
                cx,
            ));
        }
        schedule_card =
            schedule_card.child(render_inline_picker_shell("sched-picker-repeat", theme, None, list));
    }

    // Conditional Sub-Row: Weekly weekday pills
    if state.schedule_mode == ScheduledTaskModalMode::Weekly {
        schedule_card = schedule_card.child(
            div()
                .id("sched-modal-weekly-row")
                .w_full()
                .flex_shrink_0()
                .border_t_1()
                .border_color(theme.line_subtle)
                .px(px(14.))
                .py(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(if layout.compact_narrow { 4. } else { 6. }))
                .children(ScheduleWeekday::ALL.into_iter().map(|wd| {
                    let selected = state.weekdays.contains(&wd);
                    div()
                        .id(SharedString::from(format!("sched-modal-wd-{}", wd.code())))
                        .flex_1()
                        .min_w(px(0.))
                        .h(px(32.))
                        .rounded_full()
                        .border_1()
                        .border_color(if selected {
                            theme.ink.opacity(0.0)
                        } else {
                            theme.line
                        })
                        .bg(if selected {
                            theme.ink
                        } else {
                            theme.panel.opacity(0.0)
                        })
                        .cursor_pointer()
                        .hover(move |s| {
                            if selected {
                                s.opacity(0.92)
                            } else {
                                s.bg(theme.subtle_fill()).text_color(theme.text)
                            }
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(font_px)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if selected {
                            theme.ink_fg
                        } else {
                            theme.text_muted
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_scheduled_task_modal_weekday(wd, cx);
                            cx.stop_propagation();
                        }))
                        .child(wd.zh_char())
                })),
        );
    }

    // Conditional Sub-Row: Interval value + unit
    if state.schedule_mode == ScheduledTaskModalMode::Interval {
        let unit_open = state.active_picker == Some(ScheduledTaskModalPicker::IntervalUnit);
        let invalid_interval = !sched_valid;
        schedule_card = schedule_card.child(
            div()
                .id("sched-modal-interval-row")
                .w_full()
                .flex_shrink_0()
                .min_h(px(46.))
                .border_t_1()
                .border_color(theme.line_subtle)
                .px(px(16.))
                .py(px(6.))
                .flex()
                .when(layout.compact_narrow, |r| r.flex_col().items_stretch().gap(px(6.)))
                .when(!layout.compact_narrow, |r| {
                    r.flex_row().items_center().justify_between().gap(px(12.))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(font_px)
                        .text_color(theme.text)
                        .child("频率"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .w(px(76.))
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(theme.r_control)
                                .bg(if invalid_interval {
                                    theme.bad.opacity(0.11)
                                } else {
                                    theme.panel
                                })
                                .border_1()
                                .border_color(if invalid_interval {
                                    theme.bad.opacity(0.45)
                                } else {
                                    theme.line
                                })
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .child(
                                    Input::new(props.interval_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(font_px),
                                ),
                        )
                        .child(
                            div()
                                .id("sched-modal-interval-unit-btn")
                                .px(px(10.))
                                .py(px(5.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.subtle_fill()))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .text_size(font_px)
                                .text_color(theme.text_muted)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_scheduled_task_modal_picker(
                                        ScheduledTaskModalPicker::IntervalUnit,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }))
                                .child(state.interval_unit.label())
                                .child(
                                    svg()
                                        .path(if unit_open {
                                            IconName::ChevronUp.path()
                                        } else {
                                            IconName::ChevronDown.path()
                                        })
                                        .size(px(14.))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                ),
        );
        if unit_open {
            let mut list = div().w_full().flex().flex_col().gap(px(2.));
            for unit in ScheduledIntervalUnit::ALL {
                list = list.child(render_picker_option_row(
                    format!("sched-modal-unit-{}", unit.code()),
                    theme,
                    font_px,
                    unit.label().to_string(),
                    None,
                    None,
                    None,
                    None,
                    state.interval_unit == unit,
                    move |this, _, _, cx| {
                        this.set_scheduled_task_modal_interval_unit(unit, cx);
                        cx.stop_propagation();
                    },
                    cx,
                ));
            }
            schedule_card = schedule_card.child(render_inline_picker_shell(
                "sched-picker-interval-unit",
                theme,
                None,
                list,
            ));
        }
    }

    // Conditional Sub-Row: Once date (YYYY-MM-DD) + quick presets
    if state.schedule_mode == ScheduledTaskModalMode::Once {
        let once_quick_open = state.active_picker == Some(ScheduledTaskModalPicker::OnceQuick);
        let invalid_once = !sched_valid;
        schedule_card = schedule_card.child(
            div()
                .id("sched-modal-once-date-row")
                .w_full()
                .flex_shrink_0()
                .min_h(px(46.))
                .border_t_1()
                .border_color(theme.line_subtle)
                .px(px(16.))
                .py(px(6.))
                .flex()
                .when(layout.compact_narrow, |r| r.flex_col().items_stretch().gap(px(6.)))
                .when(!layout.compact_narrow, |r| {
                    r.flex_row().items_center().justify_between().gap(px(12.))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(font_px)
                        .text_color(theme.text)
                        .child("日期"),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            div()
                                .w(px(136.))
                                .max_w_full()
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(theme.r_control)
                                .bg(if invalid_once {
                                    theme.bad.opacity(0.11)
                                } else {
                                    theme.panel
                                })
                                .border_1()
                                .border_color(if invalid_once {
                                    theme.bad.opacity(0.45)
                                } else {
                                    theme.line
                                })
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .child(
                                    Input::new(props.date_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(font_px),
                                ),
                        )
                        .child(
                            div()
                                .id("sched-modal-once-quick-btn")
                                .size(px(28.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.subtle_fill()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .tooltip(|window, cx| Tooltip::new("快捷日期").build(window, cx))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_scheduled_task_modal_picker(
                                        ScheduledTaskModalPicker::OnceQuick,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }))
                                .child(
                                    svg()
                                        .path(if once_quick_open {
                                            IconName::ChevronUp.path()
                                        } else {
                                            IconName::ChevronDown.path()
                                        })
                                        .size(px(14.))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                ),
        );
        if once_quick_open {
            let mut list = div().w_full().flex().flex_col().gap(px(2.));
            for (key, label, d_iso, t_hm) in once_quick_presets {
                let sub = format!("{d_iso} {t_hm}");
                list = list.child(render_picker_option_row(
                    format!("sched-modal-once-q-{key}"),
                    theme,
                    font_px,
                    label.to_string(),
                    Some(sub),
                    None,
                    None,
                    None,
                    false,
                    move |this, _, window, cx| {
                        this.apply_scheduled_task_modal_once_preset(
                            d_iso.clone(),
                            t_hm.clone(),
                            window,
                            cx,
                        );
                        cx.stop_propagation();
                    },
                    cx,
                ));
            }
            schedule_card = schedule_card.child(render_inline_picker_shell(
                "sched-picker-once-quick",
                theme,
                None,
                list,
            ));
        }
    }

    // Conditional Sub-Row: Cron 5-field expression + quick presets
    if state.schedule_mode == ScheduledTaskModalMode::Cron {
        let cron_quick_open = state.active_picker == Some(ScheduledTaskModalPicker::CronQuick);
        let invalid_cron = !sched_valid;
        schedule_card = schedule_card.child(
            div()
                .id("sched-modal-cron-row")
                .w_full()
                .flex_shrink_0()
                .min_h(px(46.))
                .border_t_1()
                .border_color(theme.line_subtle)
                .px(px(16.))
                .py(px(6.))
                .flex()
                .when(layout.compact_narrow, |r| r.flex_col().items_stretch().gap(px(6.)))
                .when(!layout.compact_narrow, |r| {
                    r.flex_row().items_center().justify_between().gap(px(12.))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(font_px)
                        .text_color(theme.text)
                        .child("表达式"),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .flex_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .max_w(px(230.))
                                .px(px(8.))
                                .py(px(3.))
                                .rounded(theme.r_control)
                                .bg(if invalid_cron {
                                    theme.bad.opacity(0.11)
                                } else {
                                    theme.panel
                                })
                                .border_1()
                                .border_color(if invalid_cron {
                                    theme.bad.opacity(0.45)
                                } else {
                                    theme.line
                                })
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .child(
                                    Input::new(props.cron_input)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(font_px),
                                ),
                        )
                        .child(
                            div()
                                .id("sched-modal-cron-quick-btn")
                                .size(px(28.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.subtle_fill()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .tooltip(|window, cx| Tooltip::new("常用 Cron").build(window, cx))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_scheduled_task_modal_picker(
                                        ScheduledTaskModalPicker::CronQuick,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }))
                                .child(
                                    svg()
                                        .path(if cron_quick_open {
                                            IconName::ChevronUp.path()
                                        } else {
                                            IconName::ChevronDown.path()
                                        })
                                        .size(px(14.))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                ),
        );
        if cron_quick_open {
            let mut list = div().w_full().flex().flex_col().gap(px(2.));
            for (idx, (expr, desc)) in QUICK_SCHEDULE_CRONS.into_iter().enumerate() {
                let selected = state.cron_expr_draft.trim() == expr;
                list = list.child(render_picker_option_row(
                    format!("sched-modal-cron-q-{idx}"),
                    theme,
                    font_px,
                    expr.to_string(),
                    Some(desc.to_string()),
                    None,
                    None,
                    None,
                    selected,
                    move |this, _, window, cx| {
                        this.apply_scheduled_task_modal_cron_preset(expr.to_string(), window, cx);
                        cx.stop_propagation();
                    },
                    cx,
                ));
            }
            schedule_card = schedule_card.child(render_inline_picker_shell(
                "sched-picker-cron-quick",
                theme,
                None,
                list,
            ));
        }
    }

    // Row 2: Time (for daily / workdays / weekly / once)
    if state.schedule_mode.uses_time_row() {
        let time_open = state.active_picker == Some(ScheduledTaskModalPicker::Time);
        let time_invalid = parse_and_normalize_hh_mm(&state.time_draft).is_err();
        schedule_card = schedule_card.child(
            div()
                .id("sched-modal-time-row")
                .w_full()
                .flex_shrink_0()
                .min_h(px(46.))
                .border_t_1()
                .border_color(theme.line_subtle)
                .px(px(16.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.subtle_fill()))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_scheduled_task_modal_time_picker(window, cx);
                    cx.stop_propagation();
                }))
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(font_px)
                        .text_color(theme.text)
                        .child("时间"),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .flex_1()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .font_features(theme.tabular_nums())
                                .text_size(font_px)
                                .text_color(if time_invalid {
                                    theme.bad
                                } else {
                                    theme.text_muted
                                })
                                .child(time_display),
                        )
                        .child(
                            svg()
                                .path(if time_open {
                                    IconName::ChevronUp.path()
                                } else {
                                    IconName::ChevronDown.path()
                                })
                                .size(px(14.))
                                .text_color(theme.text_faint)
                                .flex_shrink_0(),
                        ),
                ),
        );

        if time_open {
            let norm_time = parse_and_normalize_hh_mm(&state.time_draft)
                .ok()
                .map(|(_, _, n)| n);
            let time_picker = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(8.))
                .p(px(4.))
                .child(
                    div()
                        .w_full()
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(theme.r_control)
                        .bg(if time_invalid {
                            theme.bad.opacity(0.11)
                        } else {
                            theme.panel
                        })
                        .border_1()
                        .border_color(if time_invalid {
                            theme.bad.opacity(0.45)
                        } else {
                            theme.line_strong
                        })
                        .font(theme.fonts.mono_font.clone())
                        .font_features(theme.tabular_nums())
                        .child(
                            Input::new(props.time_input)
                                .appearance(false)
                                .bordered(false)
                                .text_size(font_px),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(QUICK_SCHEDULE_TIMES.into_iter().map(|t| {
                            let selected = norm_time.as_deref() == Some(t);
                            div()
                                .id(SharedString::from(format!("sched-modal-time-q-{t}")))
                                .px(px(10.))
                                .py(px(4.))
                                .rounded(theme.r_control)
                                .border_1()
                                .border_color(if selected {
                                    theme.line_strong
                                } else {
                                    theme.line.opacity(0.0)
                                })
                                .bg(if selected {
                                    theme.active
                                } else {
                                    theme.panel
                                })
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(font_px)
                                .text_color(if selected {
                                    theme.text
                                } else {
                                    theme.text_muted
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply_scheduled_task_modal_quick_time(
                                        t.to_string(),
                                        window,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }))
                                .child(t)
                        })),
                );
            schedule_card = schedule_card.child(render_inline_picker_shell(
                "sched-picker-time",
                theme,
                None,
                time_picker,
            ));
        }
    }

    // Build Advanced Collapsible Panel (`R224-04`: `flex_shrink_0` on panel and every child card)
    let mut adv_panel = div()
        .id("sched-modal-adv-panel")
        .mt(px(8.))
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(6.));

    if state.advanced_open {
        // 1. Workspace
        let ws_open = state.active_picker == Some(ScheduledTaskModalPicker::Workspace);
        let mut ws_card = div()
            .w_full()
            .flex_shrink_0()
            .rounded(theme.r_shell)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("sched-modal-workspace-row")
                    .w_full()
                    .flex_shrink_0()
                    .min_h(px(42.))
                    .px(px(16.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.subtle_fill()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_scheduled_task_modal_workspace_picker(window, cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(font_px)
                            .text_color(theme.text)
                            .child("工作区"),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(theme.text_muted)
                                    .child(ws_display),
                            )
                            .child(
                                svg()
                                    .path(if ws_open {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(14.))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0(),
                            ),
                    ),
            );
        if ws_open {
            let filtered_ws = sorted_workspaces_for_picker(store, &ws_search_val);
            let mut ws_inner = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .w_full()
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::Search.path())
                                .size(px(13.))
                                .text_color(theme.text_ghost)
                                .flex_shrink_0(),
                        )
                        .child(
                            div().flex_1().min_w(px(0.)).child(
                                Input::new(props.ws_search_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .text_size(font_px),
                            ),
                        ),
                );
            let mut ws_list = div()
                .id("sched-picker-ws-list")
                .w_full()
                .max_h(px(layout.picker_max_h))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.));
            if filtered_ws.is_empty() {
                ws_list = ws_list.child(
                    div()
                        .px(px(10.))
                        .py(px(8.))
                        .text_size(font_px)
                        .text_color(theme.text_ghost)
                        .child("无匹配工作区"),
                );
            } else {
                for (ws, is_current) in filtered_ws {
                    let ws_id = ws.id.clone();
                    let selected = ws.id == state.workspace_id;
                    ws_list = ws_list.child(render_picker_option_row(
                        format!("sched-modal-ws-{}", ws.id),
                        theme,
                        font_px,
                        ws.name.clone(),
                        (!ws.path.trim().is_empty()).then(|| ws.path.clone()),
                        None,
                        None,
                        is_current.then_some("当前"),
                        selected,
                        move |this, _, _, cx| {
                            this.set_scheduled_task_modal_workspace(ws_id.clone(), cx);
                            cx.stop_propagation();
                        },
                        cx,
                    ));
                }
            }
            ws_inner = ws_inner.child(ws_list);
            ws_card = ws_card.child(render_inline_picker_shell(
                "sched-picker-workspace",
                theme,
                None,
                ws_inner,
            ));
        }
        adv_panel = adv_panel.child(ws_card);

        // 2. Model (Engine + Model)
        let model_open = state.active_picker == Some(ScheduledTaskModalPicker::Model);
        let mut model_card = div()
            .w_full()
            .flex_shrink_0()
            .rounded(theme.r_shell)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("sched-modal-model-row")
                    .w_full()
                    .flex_shrink_0()
                    .min_h(px(42.))
                    .px(px(16.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.subtle_fill()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_scheduled_task_modal_picker(ScheduledTaskModalPicker::Model, cx);
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(font_px)
                            .text_color(theme.text)
                            .child("模型"),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(theme.text_muted)
                                    .child(model_display),
                            )
                            .child(
                                svg()
                                    .path(if model_open {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(14.))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0(),
                            ),
                    ),
            );
        if model_open {
            let model_list = render_model_catalog_list(
                theme,
                store,
                state.harness,
                state.model_id.as_deref(),
                font_px,
                "sched-primary-m",
                |h, mid, this, cx| {
                    this.set_scheduled_task_modal_model(h, mid, cx);
                    cx.stop_propagation();
                },
                cx,
            );
            model_card = model_card.child(render_inline_picker_shell(
                "sched-picker-model",
                theme,
                Some(layout.picker_max_h),
                model_list,
            ));
        }
        adv_panel = adv_panel.child(model_card);

        // 3. Thinking Level (dynamically synced with harness + model)
        let thinking_open = state.active_picker == Some(ScheduledTaskModalPicker::Thinking);
        let mut thinking_card = div()
            .w_full()
            .flex_shrink_0()
            .rounded(theme.r_shell)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("sched-modal-thinking-row")
                    .w_full()
                    .flex_shrink_0()
                    .min_h(px(42.))
                    .px(px(16.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.subtle_fill()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_scheduled_task_modal_picker(
                            ScheduledTaskModalPicker::Thinking,
                            cx,
                        );
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(font_px)
                            .text_color(theme.text)
                            .child("思考强度"),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(theme.text_muted)
                                    .child(thinking_display),
                            )
                            .child(
                                svg()
                                    .path(if thinking_open {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(14.))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0(),
                            ),
                    ),
            );
        if thinking_open {
            let mut list = div().w_full().flex().flex_col().gap(px(2.));
            list = list.child(render_picker_option_row(
                "sched-modal-th-default",
                theme,
                font_px,
                "跟随默认".to_string(),
                None,
                None,
                None,
                None,
                state.thinking_level.is_none(),
                |this, _, _, cx| {
                    this.set_scheduled_task_modal_thinking(None, cx);
                    cx.stop_propagation();
                },
                cx,
            ));
            for lvl in allowed_thinking {
                list = list.child(render_picker_option_row(
                    format!("sched-modal-th-{}", lvl.code()),
                    theme,
                    font_px,
                    lvl.label().to_string(),
                    None,
                    None,
                    None,
                    None,
                    state.thinking_level == Some(lvl),
                    move |this, _, _, cx| {
                        this.set_scheduled_task_modal_thinking(Some(lvl), cx);
                        cx.stop_propagation();
                    },
                    cx,
                ));
            }
            thinking_card = thinking_card.child(render_inline_picker_shell(
                "sched-picker-thinking",
                theme,
                None,
                list,
            ));
        }
        adv_panel = adv_panel.child(thinking_card);

        // 4. Fallback chain (switch + 1-2 backups + triggers)
        let fallback_open = state.active_picker == Some(ScheduledTaskModalPicker::Fallback);
        let mut fallback_card = div()
            .w_full()
            .flex_shrink_0()
            .rounded(theme.r_shell)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("sched-modal-fallback-row")
                    .w_full()
                    .flex_shrink_0()
                    .min_h(px(42.))
                    .px(px(16.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.subtle_fill()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_scheduled_task_modal_picker(
                            ScheduledTaskModalPicker::Fallback,
                            cx,
                        );
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(font_px)
                            .text_color(theme.text)
                            .child("失败回退"),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(theme.text_muted)
                                    .child(fallback_display),
                            )
                            .child(
                                svg()
                                    .path(if fallback_open {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(14.))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0(),
                            ),
                    ),
            );
        if fallback_open {
            fallback_card = fallback_card.child(render_fallback_editor(
                theme, store, state, &layout, font_px, cx,
            ));
        }
        adv_panel = adv_panel.child(fallback_card);

        // 5. Permission mode (Plan A: default AutoWorkspace, confirm on FullAutoDangerous)
        let perm_open = state.active_picker == Some(ScheduledTaskModalPicker::Permission);
        let mut perm_card = div()
            .w_full()
            .flex_shrink_0()
            .rounded(theme.r_shell)
            .border_1()
            .border_color(theme.line)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("sched-modal-permission-row")
                    .w_full()
                    .flex_shrink_0()
                    .min_h(px(42.))
                    .px(px(16.))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.subtle_fill()))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_scheduled_task_modal_picker(
                            ScheduledTaskModalPicker::Permission,
                            cx,
                        );
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_size(font_px)
                            .text_color(theme.text)
                            .child("权限模式"),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(
                                        if state.permission_mode
                                            == Some(DefaultApprovalMode::FullAutoDangerous)
                                        {
                                            theme.bad
                                        } else {
                                            theme.text_muted
                                        },
                                    )
                                    .child(permission_display),
                            )
                            .child(
                                svg()
                                    .path(if perm_open {
                                        IconName::ChevronUp.path()
                                    } else {
                                        IconName::ChevronDown.path()
                                    })
                                    .size(px(14.))
                                    .text_color(theme.text_faint)
                                    .flex_shrink_0(),
                            ),
                    ),
            );
        if perm_open {
            let mut list = div().w_full().flex().flex_col().gap(px(2.));
            for mode in SCHEDULED_PERMISSION_OPTIONS {
                let tone = match mode {
                    DefaultApprovalMode::OnRequest => Some(theme.caution),
                    DefaultApprovalMode::FullAutoDangerous => Some(theme.bad),
                    _ => None,
                };
                list = list.child(render_picker_option_row(
                    format!("sched-modal-perm-{}", mode.key()),
                    theme,
                    font_px,
                    scheduled_permission_label(mode).to_string(),
                    Some(scheduled_permission_desc(mode).to_string()),
                    tone,
                    None,
                    None,
                    state.permission_mode == Some(mode),
                    move |this, _, _, cx| {
                        this.select_scheduled_task_modal_permission(mode, cx);
                        cx.stop_propagation();
                    },
                    cx,
                ));
            }
            perm_card = perm_card.child(render_inline_picker_shell(
                "sched-picker-permission",
                theme,
                None,
                list,
            ));
        }
        adv_panel = adv_panel.child(perm_card);

        // 6. Optional Task Name (auto-derived placeholder <=24 chars + quick reset)
        let has_custom_name = !custom_name_val.trim().is_empty();
        adv_panel = adv_panel.child(
            div()
                .id("sched-modal-name-row")
                .w_full()
                .flex_shrink_0()
                .min_h(px(42.))
                .px(px(16.))
                .py(px(if layout.compact_narrow { 8. } else { 4. }))
                .rounded(theme.r_shell)
                .border_1()
                .border_color(theme.line)
                .flex()
                .when(layout.compact_narrow, |r| r.flex_col().items_stretch().gap(px(6.)))
                .when(!layout.compact_narrow, |r| {
                    r.flex_row().items_center().justify_between().gap(px(12.))
                })
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(font_px)
                        .text_color(theme.text)
                        .child("任务名称"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_end()
                        .gap(px(6.))
                        .when(has_custom_name, |row| {
                            row.child(
                                div()
                                    .id("btn-sched-name-reset")
                                    .flex_shrink_0()
                                    .px(px(6.))
                                    .py(px(2.))
                                    .rounded(theme.r_control)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.subtle_fill()).text_color(theme.text))
                                    .text_size(font_px)
                                    .text_color(theme.text_faint)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.clear_scheduled_task_modal_custom_name(window, cx);
                                        cx.stop_propagation();
                                    }))
                                    .child("自动"),
                            )
                        })
                        .child(
                            div().flex_1().min_w(px(0.)).child(
                                Input::new(props.name_input)
                                    .appearance(false)
                                    .bordered(false)
                                    .text_size(font_px),
                            ),
                        ),
                ),
        );

        // 7. Enable Scheduled Task Switch
        adv_panel = adv_panel.child(
            div()
                .id("sched-modal-enabled-row")
                .w_full()
                .flex_shrink_0()
                .min_h(px(42.))
                .px(px(16.))
                .rounded(theme.r_shell)
                .border_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_size(font_px)
                        .text_color(theme.text)
                        .child("启用定时任务"),
                )
                .child(render_codex_switch(
                    "btn-sched-modal-toggle-enabled",
                    state.enabled,
                    theme,
                    |this, _, _, cx| {
                        this.toggle_scheduled_task_modal_enabled(cx);
                        cx.stop_propagation();
                    },
                    cx,
                )),
        );

        // 8. Low-key 1-line CLI Utility Bar + optional expandable preview (`R224-06`: disabled on invalid schedule)
        let cli_copy_tip = cli_invalid_hint
            .clone()
            .map(|err| format!("请先修正调度设置后再复制：{err}"));
        adv_panel = adv_panel.child(
            div()
                .w_full()
                .flex_shrink_0()
                .pt(px(2.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .w_full()
                        .px(px(2.))
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("btn-sched-copy-cli")
                                .px(px(4.))
                                .py(px(3.))
                                .rounded(theme.r_control)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .text_size(font_px)
                                .text_color(if !cli_copy_enabled {
                                    theme.text_ghost.opacity(0.65)
                                } else if state.cli_copied {
                                    theme.good
                                } else {
                                    theme.text_faint
                                })
                                .when_some(cli_copy_tip, |btn, tip| {
                                    btn.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                                })
                                .when(cli_copy_enabled, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(theme.subtle_fill()).text_color(theme.text))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.copy_scheduled_task_modal_cli_command(cx);
                                            cx.stop_propagation();
                                        }))
                                })
                                .child(
                                    svg()
                                        .path(if state.cli_copied && cli_copy_enabled {
                                            IconName::Check.path()
                                        } else {
                                            IconName::Terminal.path()
                                        })
                                        .size(px(13.))
                                        .text_color(if !cli_copy_enabled {
                                            theme.text_ghost.opacity(0.65)
                                        } else if state.cli_copied {
                                            theme.good
                                        } else {
                                            theme.text_faint
                                        })
                                        .flex_shrink_0(),
                                )
                                .child(if !cli_copy_enabled {
                                    "复制等效 CLI 命令（请先修正调度）"
                                } else if state.cli_copied {
                                    "已复制"
                                } else {
                                    "复制等效 CLI 命令"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-sched-preview-cli")
                                .px(px(4.))
                                .py(px(3.))
                                .rounded(theme.r_control)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.subtle_fill()).text_color(theme.text))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.))
                                .text_size(font_px)
                                .text_color(theme.text_faint)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_scheduled_task_modal_cli_preview(cx);
                                    cx.stop_propagation();
                                }))
                                .child(if state.cli_preview_open { "收起" } else { "预览" })
                                .child(
                                    svg()
                                        .path(if state.cli_preview_open {
                                            IconName::ChevronUp.path()
                                        } else {
                                            IconName::ChevronDown.path()
                                        })
                                        .size(px(13.))
                                        .text_color(theme.text_faint),
                                ),
                        ),
                )
                .when_some(cli_preview_text, |col, (is_ok, cmd)| {
                    col.child(
                        div()
                            .id("sched-modal-cli-preview")
                            .w_full()
                            .px(px(12.))
                            .py(px(8.))
                            .rounded(theme.r_control)
                            .bg(if is_ok {
                                theme.inset
                            } else {
                                theme.bad.opacity(0.08)
                            })
                            .border_1()
                            .border_color(if is_ok {
                                theme.line
                            } else {
                                theme.bad.opacity(0.30)
                            })
                            .overflow_x_scroll()
                            .whitespace_nowrap()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(font_px)
                            .text_color(if is_ok {
                                theme.text_muted
                            } else {
                                theme.bad_ink
                            })
                            .child(cmd),
                    )
                }),
        );
    }

    // Build OS Sync Error Strip (pinned right above footer when present)
    let sync_error_strip = state.sync_error_summary.clone().map(|summary| {
        let detail = state.sync_error_detail.clone();
        let detail_open = state.sync_detail_open;
        let saving = state.saving;
        div()
            .id("sched-modal-sync-error-bar")
            .flex_shrink_0()
            .mx(px(layout.body_pad_x))
            .mt(px(8.))
            .px(px(12.))
            .py(px(8.))
            .rounded(theme.r_shell)
            .bg(theme.bad.opacity(0.11))
            .border_1()
            .border_color(theme.bad.opacity(0.30))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(7.))
                            .child(
                                div()
                                    .size(px(5.))
                                    .rounded_full()
                                    .bg(theme.bad)
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_size(font_px)
                                    .text_color(theme.bad_ink)
                                    .child(summary),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .when(detail.is_some(), |acts| {
                                acts.child(
                                    div()
                                        .id("btn-sched-sync-detail")
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(theme.r_control)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.bad.opacity(0.16)))
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.bad_ink)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_scheduled_task_modal_sync_detail(cx);
                                            cx.stop_propagation();
                                        }))
                                        .child(if detail_open { "收起" } else { "详情" }),
                                )
                            })
                            .child(
                                div()
                                    .id("btn-sched-sync-retry")
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(theme.r_control)
                                    .when(!saving, |b| {
                                        b.cursor_pointer()
                                            .hover(|s| s.bg(theme.bad.opacity(0.16)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.save_scheduled_task_modal(cx);
                                                cx.stop_propagation();
                                            }))
                                    })
                                    .text_size(font_px)
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(if saving {
                                        theme.bad_ink.opacity(0.55)
                                    } else {
                                        theme.bad_ink
                                    })
                                    .child(if saving { "同步中…" } else { "重试" }),
                            ),
                    ),
            )
            .when(detail_open, |bar| {
                bar.when_some(detail, |bar, text| {
                    bar.child(
                        div()
                            .id("sched-modal-sync-error-detail")
                            .w_full()
                            .max_h(px(120.))
                            .overflow_y_scroll()
                            .pt(px(5.))
                            .border_t_1()
                            .border_color(theme.bad.opacity(0.28))
                            .font(theme.fonts.mono_font.clone())
                            .text_size(font_px)
                            .text_color(theme.text_muted)
                            .child(text),
                    )
                })
            })
    });

    // Build Footer (edit left actions + pill right actions, responsive stacking on narrow widths)
    let edit_left_actions = is_editing.then(|| {
        let run_disabled = is_dirty || state.saving;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .id("btn-sched-modal-run-once")
                    .px(px(10.))
                    .py(px(6.))
                    .rounded_full()
                    .text_size(font_px)
                    .text_color(if run_disabled {
                        theme.text_ghost.opacity(0.72)
                    } else {
                        theme.text_muted
                    })
                    .tooltip(move |window, cx| {
                        Tooltip::new(if run_disabled {
                            "请先保存修改后再运行"
                        } else {
                            "按已保存配置立即运行一次"
                        })
                        .build(window, cx)
                    })
                    .when(!run_disabled, |btn| {
                        btn.cursor_pointer()
                            .hover(|s| s.bg(theme.subtle_fill()).text_color(theme.text))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_run_scheduled_task_once_from_modal(cx);
                                cx.stop_propagation();
                            }))
                    })
                    .child("运行一次"),
            )
            .child(
                div()
                    .id("btn-sched-modal-delete")
                    .px(px(10.))
                    .py(px(6.))
                    .rounded_full()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.bad.opacity(0.11)).text_color(theme.bad))
                    .text_size(font_px)
                    .text_color(theme.text_muted)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.request_delete_scheduled_task_from_modal(cx);
                        cx.stop_propagation();
                    }))
                    .child("删除"),
            )
    });

    let right_pills = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_end()
        .gap(px(10.))
        .child(
            div()
                .id("btn-sched-modal-cancel")
                .h(px(36.))
                .px(px(18.))
                .rounded_full()
                .bg(theme.hover)
                .hover(|s| s.bg(theme.active))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .text_size(font_px)
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.text)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_scheduled_task_modal(cx);
                    cx.stop_propagation();
                }))
                .child("取消"),
        )
        .child(
            div()
                .id("btn-sched-modal-save")
                .h(px(36.))
                .px(px(20.))
                .rounded_full()
                .bg(if can_submit {
                    theme.ink
                } else {
                    theme.ink.opacity(0.38)
                })
                .when(can_submit, |btn| {
                    btn.cursor_pointer()
                        .hover(|s| s.opacity(0.88))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.save_scheduled_task_modal(cx);
                            cx.stop_propagation();
                        }))
                })
                .flex()
                .items_center()
                .justify_center()
                .text_size(font_px)
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(theme.ink_fg)
                .child(submit_label),
        );

    let footer = div()
        .id("sched-modal-footer")
        .flex_shrink_0()
        .px(px(layout.body_pad_x))
        .pt(px(14.))
        .pb(px(layout.footer_pad_bottom))
        .flex()
        .when(layout.footer_stacked && is_editing, |f| {
            f.flex_col().items_stretch().gap(px(10.))
        })
        .when(!(layout.footer_stacked && is_editing), |f| {
            f.flex_row().items_center().justify_between().gap(px(12.))
        })
        .when_some(edit_left_actions, |f, left| f.child(left))
        .child(
            div()
                .when(!(layout.footer_stacked && is_editing), |r| r.ml_auto())
                .flex()
                .justify_end()
                .child(right_pills),
        );

    div()
        .id("scheduled-task-modal-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .bg(theme.scrim)
        .flex()
        .items_center()
        .justify_center()
        .px(px(layout.outer_pad_x))
        .py(px(layout.outer_pad_y))
        .on_click(cx.listener(|this, _, _, cx| {
            this.close_scheduled_task_modal(cx);
        }))
        .child(
            div()
                .id("scheduled-task-modal-card")
                .relative()
                .w(px(layout.modal_w))
                .max_w_full()
                .max_h(px(layout.modal_max_h))
                .rounded(theme.r_dock)
                .bg(theme.floating)
                .border_1()
                .border_color(theme.line)
                .shadow(theme.sh_overlay.clone())
                .overflow_hidden()
                .on_click(|_, _, cx| cx.stop_propagation())
                .flex()
                .flex_col()
                // Subtle 1px top highlight edge (`glass_edge`)
                .child(div().h(px(1.)).w_full().bg(theme.glass_edge).flex_shrink_0())
                // Fixed Minimal Header
                .child(
                    div()
                        .id("sched-modal-header")
                        .flex_shrink_0()
                        .px(px(layout.body_pad_x))
                        .pt(px(layout.header_pad_top))
                        .pb(px(12.))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(title_font_px)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(if is_editing {
                                    "编辑定时任务"
                                } else {
                                    "设置定时任务"
                                }),
                        )
                        .child(
                            div()
                                .id("btn-close-scheduled-task-modal")
                                .size(px(30.))
                                .rounded_full()
                                .flex_shrink_0()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.subtle_fill()))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_scheduled_task_modal(cx);
                                    cx.stop_propagation();
                                }))
                                .child(
                                    svg()
                                        .path(IconName::X.path())
                                        .size(px(15.))
                                        .text_color(theme.text_muted),
                                ),
                        ),
                )
                // Scrollable Body (`flex_1 min_h_0 overflow_y_scroll`)
                .child(
                    div()
                        .id("scheduled-task-modal-body")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .px(px(layout.body_pad_x))
                        .pt(px(2.))
                        .pb(px(6.))
                        .flex()
                        .flex_col()
                        // 1. Primary Prompt Textarea
                        .child(
                            div()
                                .id("sched-modal-prompt-wrap")
                                .w_full()
                                .flex_shrink_0()
                                .min_h(px(layout.prompt_min_h))
                                .max_h(px(layout.prompt_max_h))
                                .overflow_y_scroll()
                                .rounded(theme.r_shell)
                                .bg(theme.panel)
                                .border_1()
                                .border_color(theme.line)
                                .px(px(14.))
                                .py(px(10.))
                                .child(
                                    Textarea::new(props.prompt_textarea)
                                        .appearance(false)
                                        .bordered(false)
                                        .text_size(font_px),
                                ),
                        )
                        // 2. Core Schedule Grouped List Card
                        .child(schedule_card)
                        // 3. Single-Line Quiet Status Readout (turns soft red on invalid input)
                        .child(
                            div()
                                .flex_shrink_0()
                                .pt(px(8.))
                                .px(px(4.))
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .id("sched-modal-quiet-status")
                                        .w_full()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        .font_features(theme.tabular_nums())
                                        .text_size(font_px)
                                        .text_color(if !sched_valid {
                                            theme.bad
                                        } else {
                                            theme.text_faint
                                        })
                                        .when(sched_valid && eval.can_peek, |s| {
                                            s.cursor_pointer()
                                                .hover(|h| h.text_color(theme.text_muted))
                                                .tooltip(|window, cx| {
                                                    Tooltip::new("点击查看后续 2 次触发时间")
                                                        .build(window, cx)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_scheduled_task_modal_peek_runs(cx);
                                                    cx.stop_propagation();
                                                }))
                                        })
                                        .when(!sched_valid, |row| {
                                            row.child(
                                                div()
                                                    .size(px(5.))
                                                    .rounded_full()
                                                    .bg(theme.bad)
                                                    .flex_shrink_0(),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .child(eval.status_line),
                                        ),
                                )
                                .when(sched_valid && state.peek_next_runs, |wrap| {
                                    wrap.when_some(eval.peek_line, |w, peek| {
                                        w.child(
                                            div()
                                                .pl(px(11.))
                                                .font_features(theme.tabular_nums())
                                                .text_size(font_px)
                                                .text_color(theme.text_ghost)
                                                .child(peek),
                                        )
                                    })
                                }),
                        )
                        // 4. Collapsible Advanced Toggle Row (Default Collapsed)
                        .child(
                            div()
                                .id("btn-sched-modal-adv-toggle")
                                .flex_shrink_0()
                                .mt(px(14.))
                                .w_full()
                                .px(px(2.))
                                .py(px(4.))
                                .cursor_pointer()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(12.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_scheduled_task_modal_advanced(cx);
                                    cx.stop_propagation();
                                }))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .text_size(font_px)
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("高级")
                                        .child(
                                            svg()
                                                .path(if state.advanced_open {
                                                    IconName::ChevronUp.path()
                                                } else {
                                                    IconName::ChevronDown.path()
                                                })
                                                .size(px(14.))
                                                .text_color(theme.text_faint),
                                        ),
                                )
                                .when(!state.advanced_open, |row| {
                                    row.child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .text_right()
                                            .text_size(font_px)
                                            .text_color(theme.text_ghost)
                                            .child(adv_summary),
                                    )
                                }),
                        )
                        // 5. Expanded Advanced Rows
                        .when(state.advanced_open, |body| body.child(adv_panel))
                        // Optional validation/transient feedback fallback
                        .when_some(state.feedback.clone(), |body, (ok, msg)| {
                            body.child(
                                div()
                                    .flex_shrink_0()
                                    .mt(px(8.))
                                    .px(px(10.))
                                    .py(px(6.))
                                    .rounded(theme.r_control)
                                    .bg(if ok {
                                        theme.good.opacity(0.12)
                                    } else {
                                        theme.bad.opacity(0.11)
                                    })
                                    .border_1()
                                    .border_color(if ok {
                                        theme.good.opacity(0.35)
                                    } else {
                                        theme.bad.opacity(0.35)
                                    })
                                    .text_size(font_px)
                                    .text_color(if ok { theme.good_ink } else { theme.bad_ink })
                                    .child(msg),
                            )
                        }),
                )
                // Pinned Single-Line OS Sync Failure Strip (Above Footer)
                .children(sync_error_strip)
                // Fixed Minimal Pill Footer
                .child(footer)
                // Inline Confirm Sheet Overlay (Dirty Discard / FullAuto / RunOnce / Delete)
                .when_some(state.confirm_sheet, |card, kind| {
                    card.child(render_inline_confirm_sheet(
                        theme,
                        kind,
                        font_px,
                        title_font_px,
                        cx,
                    ))
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::schedule::{OsSchedulerKind, local_civil_to_epoch_ms};

    const UTC8: i32 = 8 * 60;

    fn sample_record(status: Option<ScheduledRunStatus>, err: Option<&str>) -> ScheduledTaskRecord {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 2, 0, UTC8);
        ScheduledTaskRecord {
            id: "sched-test-1".into(),
            workspace_id: "ws-1".into(),
            name: "每日回归巡检".into(),
            prompt: "执行回归巡检".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            fallback_models: Vec::new(),
            fallback_triggers: Vec::new(),
            spec: ScheduleSpec::Daily { hour: 9, minute: 0 },
            enabled: true,
            next_run_at_ms: Some(local_civil_to_epoch_ms(2026, 12, 25, 9, 0, UTC8)),
            last_run_id: Some("run-1".into()),
            last_thread_id: Some("thr-sched-1".into()),
            last_run_status: status,
            last_run_at_ms: Some(now - 3_600_000),
            last_finished_at_ms: Some(now - 3_500_000),
            last_error: err.map(str::to_string),
            last_result_summary: Some("一切正常".into()),
            consecutive_failures: if status == Some(ScheduledRunStatus::Failed) {
                2
            } else {
                0
            },
            os_scheduler_backend: OsSchedulerKind::WindowsSchtasks,
            os_scheduler_task_id: Some(r"\Pocket4D\p4d-schedule-sched-test-1".into()),
            os_sync_state: OsSyncState::Synced,
            os_sync_error: None,
            os_synced_at_ms: Some(now),
            created_at_ms: now - 86_400_000,
            updated_at_ms: now,
        }
    }

    #[test]
    fn wo_159_silent_success_produces_no_unread_no_bold_and_shows_next_run_at_15px_plus() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 2, 0, UTC8);
        let task = sample_record(Some(ScheduledRunStatus::Succeeded), None);
        let vm = build_scheduled_task_row_view_model(&task, None, now, UTC8, 15.0);

        assert!(!vm.show_failure_alert);
        assert!(!vm.show_unread_dot);
        assert!(!vm.title_bold);
        assert_eq!(vm.failure_badge_label, None);
        assert_eq!(vm.failure_reason_summary, None);
        assert_eq!(vm.trailing_next_run_label, "下次 09:00");
        assert!(vm.font_size_px >= MIN_FONT_SIZE_DIP);

        // Silent unread policy: scheduled tasks NEVER mark unread; ordinary chats still do.
        assert!(!should_mark_thread_unread_on_turn_finish(
            true,
            TurnOutcome::Done,
            false
        ));
        assert!(!should_notify_scheduled_task_completion(
            ScheduledRunStatus::Succeeded
        ));
        assert!(should_mark_thread_unread_on_turn_finish(
            false,
            TurnOutcome::Done,
            false
        ));
        assert!(!should_mark_thread_unread_on_turn_finish(
            false,
            TurnOutcome::Done,
            true
        ));
    }

    #[test]
    fn wo_159_strong_failure_state_surfaces_alert_badge_and_reason_in_sidebar_and_banner() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 2, 0, UTC8);
        let task = sample_record(
            Some(ScheduledRunStatus::Failed),
            Some("MCP 网关连接超时（30s）"),
        );

        let row_vm = build_scheduled_task_row_view_model(&task, None, now, UTC8, 15.0);
        assert!(row_vm.show_failure_alert);
        assert!(row_vm.title_bold);
        assert!(!row_vm.show_unread_dot);
        assert_eq!(row_vm.failure_badge_label.as_deref(), Some("失败 ×2"));
        assert_eq!(
            row_vm.failure_reason_summary.as_deref(),
            Some("MCP 网关连接超时（30s）")
        );
        assert!(row_vm.font_size_px >= 15.0);

        let runs = vec![ScheduledTaskRunRecord {
            run_id: "run-1".into(),
            task_id: task.id.clone(),
            thread_id: Some("thr-sched-1".into()),
            trigger_source: "os_scheduler".into(),
            status: ScheduledRunStatus::Failed,
            started_at_ms: now - 3_600_000,
            finished_at_ms: Some(now - 3_540_000),
            error_summary: Some("MCP 网关连接超时（30s）".into()),
            result_summary: None,
            owner_pid: None,
        }];
        let banner_vm =
            build_scheduled_task_banner_view_model(&task, &runs, "thr-sched-1", now, UTC8);
        assert!(banner_vm.is_failure_alert);
        assert_eq!(
            banner_vm.failure_headline.as_deref(),
            Some("定时任务连续失败 2 次 · 每日回归巡检")
        );
        assert_eq!(
            banner_vm.failure_reason.as_deref(),
            Some("MCP 网关连接超时（30s）")
        );
    }

    #[test]
    fn wo_159_modal_spec_parser_handles_all_modes() {
        let mut wds = BTreeSet::new();
        wds.insert(ScheduleWeekday::Mon);
        wds.insert(ScheduleWeekday::Fri);

        assert_eq!(
            parse_scheduled_task_modal_spec(ScheduledTaskModalMode::Interval, "45", &wds, UTC8)
                .unwrap(),
            ScheduleSpec::Interval { every_minutes: 45 }
        );
        assert_eq!(
            parse_scheduled_task_modal_spec(ScheduledTaskModalMode::Daily, "09:30", &wds, UTC8)
                .unwrap(),
            ScheduleSpec::Daily {
                hour: 9,
                minute: 30
            }
        );
        assert_eq!(
            parse_scheduled_task_modal_spec(ScheduledTaskModalMode::Weekly, "10:15", &wds, UTC8)
                .unwrap(),
            ScheduleSpec::Weekly {
                weekdays: vec![ScheduleWeekday::Mon, ScheduleWeekday::Fri],
                hour: 10,
                minute: 15
            }
        );
        assert_eq!(
            parse_scheduled_task_modal_spec(
                ScheduledTaskModalMode::Once,
                "2026-12-26 09:00",
                &wds,
                UTC8
            )
            .unwrap(),
            ScheduleSpec::Once {
                run_at_ms: local_civil_to_epoch_ms(2026, 12, 26, 9, 0, UTC8)
            }
        );
        assert_eq!(
            parse_scheduled_task_modal_spec(
                ScheduledTaskModalMode::Cron,
                "0 9 * * 1-5",
                &wds,
                UTC8
            )
            .unwrap(),
            ScheduleSpec::Cron {
                expr: "0 9 * * 1-5".into()
            }
        );
        assert!(
            parse_scheduled_task_modal_spec(ScheduledTaskModalMode::Daily, "25:99", &wds, UTC8)
                .is_err()
        );
    }

    #[test]
    fn wo_224_minimal_state_machine_6_modes_tolerant_time_and_validation_errors() {
        // 2026-12-25 is Friday 08:30 +08:00
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);

        // 6 repeat modes
        assert_eq!(ScheduledTaskModalMode::ALL.len(), 6);
        assert_eq!(
            ScheduledTaskModalMode::from_spec(&ScheduleSpec::Weekly {
                weekdays: vec![
                    ScheduleWeekday::Mon,
                    ScheduleWeekday::Tue,
                    ScheduleWeekday::Wed,
                    ScheduleWeekday::Thu,
                    ScheduleWeekday::Fri,
                ],
                hour: 9,
                minute: 0,
            }),
            ScheduledTaskModalMode::Workdays
        );
        assert_eq!(
            ScheduledTaskModalMode::from_spec(&ScheduleSpec::Weekly {
                weekdays: vec![ScheduleWeekday::Mon, ScheduleWeekday::Thu],
                hour: 9,
                minute: 0,
            }),
            ScheduledTaskModalMode::Weekly
        );

        // Tolerant HH:MM normalization
        assert_eq!(
            parse_and_normalize_hh_mm("9:00").unwrap(),
            (9, 0, "09:00".to_string())
        );
        assert_eq!(
            parse_and_normalize_hh_mm("09：30").unwrap(),
            (9, 30, "09:30".to_string())
        );
        assert_eq!(
            parse_and_normalize_hh_mm("０８：０５").unwrap(),
            (8, 5, "08:05".to_string())
        );
        assert!(parse_and_normalize_hh_mm("24:00").is_err());
        assert!(parse_and_normalize_hh_mm("9:5").is_err());

        // Auto-extracted task name <= 24 chars
        assert_eq!(extract_auto_task_name("   \n  "), None);
        assert_eq!(
            extract_auto_task_name("# 每天巡检 CI 构建状态\n第二行").as_deref(),
            Some("每天巡检 CI 构建状态")
        );
        let long = extract_auto_task_name("一二三四五六七八九十一二三四五六七八九十一二三四五六七八").unwrap();
        assert_eq!(long.chars().count(), 24);

        // Live evaluation uses compute_upcoming_runs_at_ms + format_schedule_spec_summary
        let mut state = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Agy,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        state.time_draft = "9:00".into();
        let ev = state.evaluate_schedule(now, UTC8);
        assert!(ev.spec.is_ok());
        assert_eq!(ev.upcoming_runs.len(), 3);
        assert!(ev.status_line.contains("下次运行：今天 09:00"));
        assert!(ev.status_line.contains("每天 09:00"));
        assert!(ev.can_peek);
        assert!(ev.peek_line.as_deref().is_some_and(|p| p.contains("明天 09:00")));

        // Paused task readout stays informative
        state.enabled = false;
        let ev_paused = state.evaluate_schedule(now, UTC8);
        assert!(ev_paused.status_line.starts_with("已暂停"));
        state.enabled = true;

        // Invalid cases: impossible calendar date 2027-02-29
        state.switch_mode(ScheduledTaskModalMode::Once);
        state.once_date_draft = "2027-02-29".into();
        let ev_bad_date = state.evaluate_schedule(now, UTC8);
        assert!(ev_bad_date.spec.is_err());
        assert!(ev_bad_date.status_line.contains("2027-02-29"));
        assert!(state.build_draft("检查构建", "", now, UTC8).is_err());

        // Past once timestamp rejected
        state.once_date_draft = "2026-12-25".into();
        state.time_draft = "08:00".into();
        assert!(state.evaluate_schedule(now, UTC8).spec.is_err());

        // Valid future leap day 2028-02-29 accepted
        state.once_date_draft = "2028-02-29".into();
        state.time_draft = "09:00".into();
        let ev_leap = state.evaluate_schedule(now, UTC8);
        assert!(ev_leap.spec.is_ok());
        assert!(!ev_leap.can_peek);

        // Out-of-range interval rejected (0 and > 7 days)
        state.switch_mode(ScheduledTaskModalMode::Interval);
        state.interval_value_draft = "0".into();
        state.interval_unit = ScheduledIntervalUnit::Hours;
        assert!(state.evaluate_schedule(now, UTC8).spec.is_err());
        state.interval_value_draft = "8".into();
        state.interval_unit = ScheduledIntervalUnit::Days;
        assert!(state.evaluate_schedule(now, UTC8).spec.is_err());
        state.interval_value_draft = "7".into();
        assert!(state.evaluate_schedule(now, UTC8).spec.is_ok());

        // Empty weekly weekdays rejected
        state.switch_mode(ScheduledTaskModalMode::Weekly);
        state.weekdays.clear();
        assert!(state.evaluate_schedule(now, UTC8).spec.is_err());

        // Unsolvable cron (Feb 31) rejected
        state.switch_mode(ScheduledTaskModalMode::Cron);
        state.cron_expr_draft = "0 9 31 2 *".into();
        assert!(state.evaluate_schedule(now, UTC8).spec.is_err());
    }

    #[test]
    fn wo_224_non_destructive_mode_switching_preserves_all_drafts() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut state = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Codex,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        state.time_draft = "14:35".into();
        state.switch_mode(ScheduledTaskModalMode::Interval);
        state.interval_value_draft = "3".into();
        state.interval_unit = ScheduledIntervalUnit::Hours;

        state.switch_mode(ScheduledTaskModalMode::Once);
        state.once_date_draft = "2027-06-15".into();

        state.switch_mode(ScheduledTaskModalMode::Cron);
        state.cron_expr_draft = "30 18 * * 5".into();

        state.switch_mode(ScheduledTaskModalMode::Weekly);
        state.weekdays = [ScheduleWeekday::Tue, ScheduleWeekday::Thu]
            .into_iter()
            .collect();

        state.switch_mode(ScheduledTaskModalMode::Workdays);
        state.switch_mode(ScheduledTaskModalMode::Daily);

        // Every mode's draft survived non-destructively
        assert_eq!(state.time_draft, "14:35");
        assert_eq!(state.interval_value_draft, "3");
        assert_eq!(state.interval_unit, ScheduledIntervalUnit::Hours);
        assert_eq!(state.once_date_draft, "2027-06-15");
        assert_eq!(state.cron_expr_draft, "30 18 * * 5");
        assert_eq!(
            state.weekdays,
            [ScheduleWeekday::Tue, ScheduleWeekday::Thu]
                .into_iter()
                .collect()
        );
    }

    #[test]
    fn wo_224_edit_roundtrip_preserves_model_thinking_permission_and_fallbacks() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut store = WorkbenchStore::with_demo_data();
        store.available_models.push(ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            harness: HarnessKind::Agy,
            context_window_tokens: Some(1_000_000),
            supports_image: Some(true),
            supported_thinking_levels: vec![
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh,
            ],
        });
        store.available_models.push(ModelOption {
            id: "gpt-6.1-terra".into(),
            label: "GPT-6.1 Terra".into(),
            harness: HarnessKind::Codex,
            context_window_tokens: Some(200_000),
            supports_image: Some(true),
            supported_thinking_levels: vec![ThinkingLevel::Off, ThinkingLevel::Low],
        });

        let mut record = sample_record(Some(ScheduledRunStatus::Succeeded), None);
        record.harness = HarnessKind::Agy;
        record.model_id = Some("gemini-4-neon".into());
        record.thinking_level = Some(ThinkingLevel::XHigh);
        record.permission_mode = Some("plan".into());
        record.fallback_models = vec![
            ScheduledTaskFallbackTarget {
                harness: HarnessKind::Pi,
                model_id: Some("office/cpa/gpt-6.3-astra".into()),
                thinking_level: Some(ThinkingLevel::Max),
            },
            ScheduledTaskFallbackTarget {
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.3-codex".into()),
                thinking_level: Some(ThinkingLevel::High),
            },
        ];
        record.fallback_triggers = vec![
            ScheduledTaskFallbackTrigger::RateLimit,
            ScheduledTaskFallbackTrigger::QuotaExhausted,
        ];
        record.spec = ScheduleSpec::Weekly {
            weekdays: vec![
                ScheduleWeekday::Mon,
                ScheduleWeekday::Tue,
                ScheduleWeekday::Wed,
                ScheduleWeekday::Thu,
                ScheduleWeekday::Fri,
            ],
            hour: 9,
            minute: 15,
        };

        let mut modal = ScheduledTaskModalState::from_record(&record, now, UTC8);
        assert_eq!(modal.schedule_mode, ScheduledTaskModalMode::Workdays);
        assert_eq!(modal.time_draft, "09:15");
        assert_eq!(modal.model_id.as_deref(), Some("gemini-4-neon"));
        assert_eq!(modal.thinking_level, Some(ThinkingLevel::XHigh));
        assert_eq!(modal.permission_mode, Some(DefaultApprovalMode::PlanOnly));
        assert!(modal.fallback_enabled);
        assert_eq!(modal.fallback_models.len(), 2);
        assert_eq!(modal.fallback_triggers.len(), 2);
        assert!(!modal.is_dirty(&record.prompt, &record.name));

        // Round-trip build_draft preserves every single field losslessly
        let draft = modal
            .build_draft(&record.prompt, &record.name, now, UTC8)
            .expect("roundtrip draft");
        assert_eq!(draft.id.as_deref(), Some("sched-test-1"));
        assert_eq!(draft.harness, HarnessKind::Agy);
        assert_eq!(draft.model_id.as_deref(), Some("gemini-4-neon"));
        assert_eq!(draft.thinking_level, Some(ThinkingLevel::XHigh));
        assert_eq!(draft.permission_mode.as_deref(), Some("plan"));
        assert_eq!(draft.fallback_models, record.fallback_models);
        assert_eq!(draft.fallback_triggers, record.fallback_triggers);
        assert_eq!(draft.spec, record.spec);

        // Collapsed summary includes workspace, model, thinking, and fallback indicator
        let summary = modal.collapsed_advanced_summary(&store);
        assert!(summary.contains("Gemini 4 Neon"));
        assert!(summary.contains("极高"));
        assert!(summary.contains("↪"));
        assert!(summary.contains("+1"));

        // Switching to a model supporting only [Off, Low] clamps XHigh automatically
        let allowed_terra =
            store.available_thinking_levels_for_model(HarnessKind::Codex, Some("gpt-6.1-terra"));
        modal.select_model(
            HarnessKind::Codex,
            Some("gpt-6.1-terra".into()),
            &allowed_terra,
        );
        assert_eq!(modal.thinking_level, Some(ThinkingLevel::Off));

        // Untouched custom CLI permission string is preserved verbatim on edit
        let mut custom_perm_rec = record.clone();
        custom_perm_rec.permission_mode = Some("custom-cli-mode".into());
        let custom_modal = ScheduledTaskModalState::from_record(&custom_perm_rec, now, UTC8);
        let custom_draft = custom_modal
            .build_draft(&custom_perm_rec.prompt, &custom_perm_rec.name, now, UTC8)
            .expect("custom perm draft");
        assert_eq!(
            custom_draft.permission_mode.as_deref(),
            Some("custom-cli-mode")
        );
    }

    #[test]
    fn wo_224_adaptive_layout_geometry_across_all_viewport_sizes_and_font_floor() {
        let cases = [
            // (vw, vh, expected_w, expected_max_h, narrow, short, stacked)
            (1440.0, 900.0, 504.0, 760.0, false, false, false),
            (1366.0, 768.0, 504.0, 720.0, false, false, false),
            (1024.0, 700.0, 504.0, 652.0, false, false, false),
            (800.0, 600.0, 504.0, 552.0, false, false, false),
            (520.0, 640.0, 488.0, 592.0, false, false, false),
            (440.0, 600.0, 408.0, 552.0, true, false, false),
            (400.0, 520.0, 368.0, 472.0, true, true, true),
            (340.0, 380.0, 320.0, 360.0, true, true, true),
        ];
        for (vw, vh, exp_w, exp_h, exp_narrow, exp_short, exp_stacked) in cases {
            let l = compute_scheduled_task_modal_layout(vw, vh, 12.0);
            assert_eq!(l.modal_w, exp_w, "width mismatch at {vw}x{vh}");
            assert_eq!(l.modal_max_h, exp_h, "max_h mismatch at {vw}x{vh}");
            assert_eq!(l.compact_narrow, exp_narrow, "narrow mismatch at {vw}x{vh}");
            assert_eq!(l.compact_short, exp_short, "short mismatch at {vw}x{vh}");
            assert_eq!(
                l.footer_stacked, exp_stacked,
                "footer_stacked mismatch at {vw}x{vh}"
            );
            assert!((140.0..=250.0).contains(&l.picker_max_h));
            // Readability floor: even if caller passed 12.0, font sizes stay >= 15.0px
            assert!(l.font_size_px >= MIN_FONT_SIZE_DIP);
            assert!(l.title_font_size_px >= 16.0);
        }

        // Defensive fallback on NaN / zero viewports
        let fallback = compute_scheduled_task_modal_layout(f32::NAN, 0.0, 15.0);
        assert_eq!(fallback.modal_w, 504.0);
        assert_eq!(fallback.modal_max_h, 752.0);
        assert!(fallback.font_size_px >= MIN_FONT_SIZE_DIP);
    }

    #[test]
    fn wo_224_plan_a_default_permission_and_plan_b_dirty_run_once_guard() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);

        // Plan A: new tasks default to AutoWorkspace across all 3 engines
        let codex_new = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Codex,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        assert_eq!(
            codex_new.permission_mode,
            Some(DefaultApprovalMode::AutoWorkspace)
        );
        assert_eq!(
            codex_new.effective_permission_mode().as_deref(),
            Some("codex-auto")
        );

        let agy_new = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Agy,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        assert_eq!(
            agy_new.effective_permission_mode().as_deref(),
            Some("accept-edits")
        );

        let pi_new = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Pi,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        assert_eq!(
            pi_new.effective_permission_mode().as_deref(),
            Some("auto_workspace")
        );
        assert!(DefaultApprovalMode::FullAutoDangerous.is_dangerous());

        // Plan B: edit modal starts clean (RunOnce allowed), any edit marks dirty (RunOnce gated)
        let rec = sample_record(Some(ScheduledRunStatus::Succeeded), None);
        let mut edit = ScheduledTaskModalState::from_record(&rec, now, UTC8);
        assert!(!edit.is_dirty(&rec.prompt, &rec.name));
        assert!(edit.is_dirty("修改后的提示词", &rec.name));
        edit.time_draft = "10:30".into();
        assert!(edit.is_dirty(&rec.prompt, &rec.name));
        edit.mark_clean(&rec.prompt, &rec.name);
        assert!(!edit.is_dirty(&rec.prompt, &rec.name));
    }

    #[test]
    fn wo_224_os_sync_failure_keeps_modal_open_locks_id_and_sanitizes_diagnostics() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut modal = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Agy,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        assert_eq!(modal.editing_task_id, None);
        let submitted = modal
            .prepare_save_submission("巡检任务", "", now, UTC8)
            .expect("prepare save");
        let assigned_id = submitted.id.clone().expect("pre-assigned valid task_id");
        assert!(workbench_core::schedule::is_valid_schedule_task_id(&assigned_id));
        assert_eq!(modal.pending_save_task_id.as_deref(), Some(assigned_id.as_str()));

        // Core saves to SQLite under assigned_id, but schtasks returns Access Denied with secret token
        let mut failed_rec = sample_record(None, None);
        failed_rec.id = assigned_id.clone();
        failed_rec.os_sync_state = OsSyncState::Error;
        failed_rec.os_sync_error = Some(
            "schtasks /Create failed (0x80070005): Access is denied; Authorization: Bearer top_secret_xyz api_key=leak123".into(),
        );

        let outcome = modal.apply_upsert_receipt(&failed_rec, None, "巡检任务", "");
        assert_eq!(outcome, ScheduledTaskUpsertOutcome::KeepOpenWithSyncError);
        assert!(!modal.saving);
        assert_eq!(modal.pending_save_task_id, None);
        assert_eq!(modal.editing_task_id.as_deref(), Some(assigned_id.as_str()));
        assert!(!modal.is_dirty("巡检任务", ""));
        let summary = modal.sync_error_summary.as_deref().expect("sync error headline");
        assert!(summary.contains("拒绝访问"));
        let detail = modal.sync_error_detail.as_deref().expect("sync error detail");
        assert!(detail.contains(&assigned_id));
        assert!(!detail.contains("top_secret_xyz"));
        assert!(!detail.contains("leak123"));
        assert!(detail.contains("[REDACTED]"));

        // Retry submission reuses the locked task ID (no duplicate creation)
        let retry_draft = modal
            .prepare_save_submission("巡检任务", "", now, UTC8)
            .expect("retry prepare");
        assert_eq!(retry_draft.id.as_deref(), Some(assigned_id.as_str()));

        // Drift also keeps modal open
        let mut drift_rec = failed_rec.clone();
        drift_rec.os_sync_state = OsSyncState::Drift;
        let outcome_drift = modal.apply_upsert_receipt(&drift_rec, None, "巡检任务", "");
        assert_eq!(outcome_drift, ScheduledTaskUpsertOutcome::KeepOpenWithSyncError);

        // Second retry succeeds and closes cleanly
        let _ = modal
            .prepare_save_submission("巡检任务", "", now, UTC8)
            .expect("second retry prepare");
        let mut ok_rec = failed_rec;
        ok_rec.os_sync_state = OsSyncState::Synced;
        ok_rec.os_sync_error = None;
        let outcome_ok = modal.apply_upsert_receipt(&ok_rec, None, "巡检任务", "");
        assert_eq!(outcome_ok, ScheduledTaskUpsertOutcome::CloseCleanly);
        assert_eq!(modal.sync_error_summary, None);
        assert_eq!(modal.sync_error_detail, None);
    }

    #[test]
    fn wo_224_equivalent_cli_command_and_workspace_pinning() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut store = WorkbenchStore::with_demo_data();
        assert!(store.workspaces.len() >= 2);
        let second_id = store.workspaces[1].id.clone();
        store.active_workspace_id = second_id.clone();

        // Active workspace is always pinned first
        let sorted = sorted_workspaces_for_picker(&store, "");
        assert_eq!(sorted[0].0.id, second_id);
        assert!(sorted[0].1);

        let mut modal = ScheduledTaskModalState::new_default(
            second_id.clone(),
            HarnessKind::Agy,
            Some("gemini-4-neon".into()),
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        modal.switch_mode(ScheduledTaskModalMode::Workdays);
        modal.fallback_enabled = true;
        modal.fallback_models = vec![ScheduledTaskFallbackTarget {
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::High),
        }];
        let ps_cmd = modal
            .try_format_equivalent_cli_command(
                "巡检构建",
                "",
                CliShellKind::PowerShell,
                now,
                UTC8,
            )
            .expect("valid schedule produces CLI");
        assert!(ps_cmd.starts_with("p4d-cli schedule create "));
        assert!(ps_cmd.contains("--workdays 09:00"));
        assert!(ps_cmd.contains("--harness agy"));
        assert!(ps_cmd.contains("--model gemini-4-neon"));
        assert!(ps_cmd.contains("--permission accept-edits"));
        assert!(ps_cmd.contains("--fallback codex:gpt-5.3-codex:high"));

        // Edit mode emits `update --task-id`
        modal.editing_task_id = Some("sched-42".into());
        let bash_cmd = modal
            .try_format_equivalent_cli_command(
                "巡检构建",
                "构建巡检",
                CliShellKind::Bash,
                now,
                UTC8,
            )
            .expect("valid edit schedule produces CLI");
        assert!(bash_cmd.starts_with("p4d-cli schedule update --task-id sched-42 "));
    }

    #[test]
    fn wo_224_r224_01_confirm_sheet_blocks_save_initiation() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut modal = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Codex,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        assert!(modal.can_initiate_save());

        for kind in [
            ScheduledTaskConfirmKind::DiscardChanges,
            ScheduledTaskConfirmKind::FullAutoPermission,
            ScheduledTaskConfirmKind::RunOnce,
            ScheduledTaskConfirmKind::DeleteTask,
        ] {
            modal.confirm_sheet = Some(kind);
            assert!(!modal.can_initiate_save(), "confirm {kind:?} must block save");
            assert!(
                modal
                    .prepare_save_submission("有效提示词", "", now, UTC8)
                    .is_err()
            );
            assert!(!modal.saving);
            assert_eq!(modal.pending_save_task_id, None);
        }

        modal.confirm_sheet = None;
        assert!(modal.can_initiate_save());
        assert!(
            modal
                .prepare_save_submission("有效提示词", "", now, UTC8)
                .is_ok()
        );
        // Once saving, duplicate save is also blocked
        assert!(!modal.can_initiate_save());
        assert!(
            modal
                .prepare_save_submission("有效提示词", "", now, UTC8)
                .is_err()
        );
    }

    #[test]
    fn wo_224_r224_02_receipt_attribution_ignores_external_and_preserves_in_flight_edits() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);

        // Case A: Idle edit modal ignores external CLI receipt for the SAME task_id without closing or wiping dirty edits
        let rec = sample_record(Some(ScheduledRunStatus::Succeeded), None);
        let mut idle_edit = ScheduledTaskModalState::from_record(&rec, now, UTC8);
        assert!(!idle_edit.matches_pending_save_receipt(&rec.id));
        let ext_outcome =
            idle_edit.apply_upsert_receipt(&rec, None, "用户正在编辑的新提示词", &rec.name);
        assert_eq!(
            ext_outcome,
            ScheduledTaskUpsertOutcome::IgnoredExternalReceipt
        );
        assert!(idle_edit.is_dirty("用户正在编辑的新提示词", &rec.name));

        // Case B: Saving new task ignores a receipt from an UNRELATED task_id (never locks wrong ID or clears saving)
        let mut creating = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Agy,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        let draft = creating
            .prepare_save_submission("初版任务说明", "", now, UTC8)
            .expect("prepare new task");
        let my_id = draft.id.clone().expect("assigned id");
        let mut other_rec = sample_record(None, None);
        other_rec.id = "sched-other-external-999".into();
        other_rec.os_sync_state = OsSyncState::Synced;
        assert!(!creating.matches_pending_save_receipt(&other_rec.id));
        let other_outcome =
            creating.apply_upsert_receipt(&other_rec, None, "初版任务说明", "");
        assert_eq!(
            other_outcome,
            ScheduledTaskUpsertOutcome::IgnoredExternalReceipt
        );
        assert!(creating.saving);
        assert_eq!(creating.editing_task_id, None);
        assert_eq!(creating.pending_save_task_id.as_deref(), Some(my_id.as_str()));

        // Case C: User continues typing while save is in flight -> matching Synced receipt updates
        // baseline to submitted snapshot, keeps modal OPEN and DIRTY with the new edits intact!
        let mut my_rec = sample_record(None, None);
        my_rec.id = my_id.clone();
        my_rec.os_sync_state = OsSyncState::Synced;
        let in_flight_outcome = creating.apply_upsert_receipt(
            &my_rec,
            None,
            "初版任务说明 + 保存等待期间追加的改动",
            "",
        );
        assert_eq!(
            in_flight_outcome,
            ScheduledTaskUpsertOutcome::KeepOpenWithNewEdits
        );
        assert!(!creating.saving);
        assert_eq!(creating.editing_task_id.as_deref(), Some(my_id.as_str()));
        // Baseline matches submitted "初版任务说明", NOT the newer unsaved text
        assert!(!creating.is_dirty("初版任务说明", ""));
        assert!(creating.is_dirty("初版任务说明 + 保存等待期间追加的改动", ""));
    }

    #[test]
    fn wo_224_r224_03_dispatch_failure_rolls_back_saving_cleanly() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut modal = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Codex,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );
        let _ = modal
            .prepare_save_submission("巡检任务", "", now, UTC8)
            .expect("prepare");
        assert!(modal.saving);
        assert!(modal.pending_save_task_id.is_some());
        assert!(modal.pending_save_snapshot.is_some());

        modal.abort_save_dispatch_error("core channel closed (Bearer secret_abc_999)");
        assert!(!modal.saving);
        assert_eq!(modal.pending_save_task_id, None);
        assert_eq!(modal.pending_save_snapshot, None);
        assert!(modal.can_initiate_save());
        let summary = modal.sync_error_summary.as_deref().expect("error summary");
        assert!(summary.contains("发送失败"));
        let detail = modal.sync_error_detail.as_deref().expect("error detail");
        assert!(!detail.contains("secret_abc_999"));
        assert!(detail.contains("[REDACTED]"));

        // Can immediately retry after dispatch failure recovery
        assert!(
            modal
                .prepare_save_submission("巡检任务", "", now, UTC8)
                .is_ok()
        );
    }

    #[test]
    fn wo_224_r224_04_small_viewport_flex_shrink_0_and_bounded_sync_error_detail() {
        // 640x480 small window geometry remains valid & short-mode aware
        let l = compute_scheduled_task_modal_layout(640.0, 480.0, 15.0);
        assert_eq!(l.modal_w, 504.0);
        assert_eq!(l.modal_max_h, 432.0);
        assert!(l.compact_short);
        assert!((140.0..=250.0).contains(&l.picker_max_h));

        let src = include_str!("scheduled_tasks.rs");
        let prod_src = src
            .split("mod tests {")
            .next()
            .expect("production source before tests module");

        // Every scrollable card/row container and inline picker shell explicitly prevents flex_shrink squishing
        for required_block in [
            "fn render_inline_picker_shell(",
            "sched-modal-schedule-card",
            "sched-modal-repeat-row",
            "sched-modal-adv-panel",
            "sched-modal-prompt-wrap",
            "btn-sched-modal-adv-toggle",
            "sched-modal-name-row",
            "sched-modal-enabled-row",
        ] {
            let chunk = prod_src
                .split(required_block)
                .nth(1)
                .unwrap_or_else(|| panic!("missing block {required_block}"));
            let head: String = chunk.chars().take(320).collect();
            assert!(
                head.contains(".flex_shrink_0()"),
                "{required_block} must declare .flex_shrink_0() to prevent vertical squishing on small viewports"
            );
        }

        // Fixed sync error detail area is strictly capped at 120px with vertical scroll
        let detail_chunk = prod_src
            .split("sched-modal-sync-error-detail")
            .nth(1)
            .expect("sync error detail element");
        let detail_head: String = detail_chunk.chars().take(260).collect();
        assert!(detail_head.contains(".max_h(px(120.))"));
        assert!(detail_head.contains(".overflow_y_scroll()"));
    }

    #[test]
    fn wo_224_r224_05_empty_fallback_models_preserves_custom_fallback_triggers_on_edit() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut rec = sample_record(Some(ScheduledRunStatus::Succeeded), None);
        rec.fallback_models = Vec::new();
        rec.fallback_triggers = vec![ScheduledTaskFallbackTrigger::RateLimit];

        let modal = ScheduledTaskModalState::from_record(&rec, now, UTC8);
        assert!(!modal.fallback_enabled);
        assert!(modal.fallback_models.is_empty());
        assert_eq!(
            modal.fallback_triggers,
            vec![ScheduledTaskFallbackTrigger::RateLimit]
        );

        // Editing ONLY the task name preserves custom fallback_triggers losslessly
        let draft = modal
            .build_draft(&rec.prompt, "仅修改任务名称", now, UTC8)
            .expect("rename draft");
        assert!(draft.fallback_models.is_empty());
        assert_eq!(
            draft.fallback_triggers,
            vec![ScheduledTaskFallbackTrigger::RateLimit]
        );
    }

    #[test]
    fn wo_224_r224_06_invalid_schedule_rejects_cli_command_instead_of_fabricating_daily() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let mut modal = ScheduledTaskModalState::new_default(
            "ws-1".into(),
            HarnessKind::Agy,
            None,
            Some(ThinkingLevel::High),
            now,
            UTC8,
        );

        // Invalid Once date 2027-02-29
        modal.switch_mode(ScheduledTaskModalMode::Once);
        modal.once_date_draft = "2027-02-29".into();
        assert!(
            modal
                .try_format_equivalent_cli_command("测试", "", CliShellKind::PowerShell, now, UTC8)
                .is_err()
        );

        // Unsolvable Cron
        modal.switch_mode(ScheduledTaskModalMode::Cron);
        modal.cron_expr_draft = "0 9 31 2 *".into();
        assert!(
            modal
                .try_format_equivalent_cli_command("测试", "", CliShellKind::Bash, now, UTC8)
                .is_err()
        );

        // Empty Weekly
        modal.switch_mode(ScheduledTaskModalMode::Weekly);
        modal.weekdays.clear();
        assert!(
            modal
                .try_format_equivalent_cli_command("测试", "", CliShellKind::PowerShell, now, UTC8)
                .is_err()
        );
    }

    #[test]
    fn wo_224_r224_09_pending_os_sync_toast_distinguishes_unconfirmed_sync() {
        let mut rec = sample_record(None, None);
        rec.os_sync_state = OsSyncState::Pending;
        rec.enabled = true;
        assert_eq!(
            format_upsert_success_toast(&rec, false),
            "定时任务已保存（后台系统同步待确认）"
        );
        assert_eq!(
            format_upsert_success_toast(&rec, true),
            "定时任务已保存（后台系统同步待确认）"
        );

        rec.os_sync_state = OsSyncState::Synced;
        assert_eq!(format_upsert_success_toast(&rec, true), "已保存并同步系统调度");
        assert_eq!(format_upsert_success_toast(&rec, false), "定时任务已创建并启用");

        rec.os_sync_state = OsSyncState::Disabled;
        rec.enabled = false;
        assert_eq!(format_upsert_success_toast(&rec, true), "已保存更改（已暂停）");
        assert_eq!(format_upsert_success_toast(&rec, false), "定时任务已保存为暂停");
    }

    #[test]
    fn wo_224_source_enforces_min_font_size_dip_and_zero_white_glare() {
        let src = include_str!("scheduled_tasks.rs");
        let prod_src = src
            .split("mod tests {")
            .next()
            .expect("production source before tests module");
        // Strictly zero hardcoded pure white glare in production modal styling
        assert!(!prod_src.contains("0xffffff"));
        assert!(!prod_src.contains("0xFFFFFF"));
        assert!(!prod_src.contains("#ffffff"));
        assert!(!prod_src.contains("#FFFFFF"));
        // Responsive clamping and MIN_FONT_SIZE_DIP floor live in module
        assert!(prod_src.contains("MIN_FONT_SIZE_DIP"));
        assert!(prod_src.contains("compute_scheduled_task_modal_layout"));
        assert!(prod_src.contains("overflow_y_scroll"));
    }
}
