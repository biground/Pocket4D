//! System-level scheduled tasks domain model, next-run calculation, runtime endpoint
//! discovery, and OS native task scheduler adapters (`WO-159`).
//!
//! Supported OS native schedulers (invoking `p4d-cli schedule trigger` without requiring the
//! desktop UI or any conversation process to stay resident):
//! - Windows Task Scheduler (`schtasks.exe` + locale-independent Task Scheduler 1.2 XML)
//! - macOS `launchd` (`~/Library/LaunchAgents/com.pocket4d.schedule.<id>.plist`)
//! - Linux `systemd --user` timers (`~/.config/systemd/user/p4d-schedule-<id>.{service,timer}`)
//! - Linux `crontab` fallback (tagged `# p4d-schedule:<id>` entries)

pub mod os_scheduler;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{HarnessKind, ThinkingLevel, ThreadCreationOrigin};

pub use os_scheduler::{
    OS_SCHEDULER_MANAGED_PREFIX, OsSchedulerContext, OsSchedulerDriver, NoopOsSchedulerDriver,
    SystemOsSchedulerDriver, build_linux_crontab_line, build_linux_systemctl_args,
    build_linux_systemd_service, build_linux_systemd_timer, build_macos_launchctl_bootout_args,
    build_macos_launchctl_bootstrap_args, build_macos_launchd_plist,
    build_windows_schtasks_create_args, build_windows_schtasks_delete_args,
    build_windows_schtasks_query_args, build_windows_task_xml, linux_systemd_unit_base,
    list_managed_crontab_task_ids, macos_launchd_label, macos_launchd_plist_path,
    rearm_triggered_task_with_driver, reconcile_os_scheduler_bidirectional,
    schedule_spec_requires_os_rearm, upsert_crontab_entry, windows_task_name,
    windows_task_xml_path,
};

/// Minimum allowed interval in minutes for [`ScheduleSpec::Interval`].
pub const MIN_INTERVAL_MINUTES: u32 = 1;
/// Maximum allowed interval in minutes for [`ScheduleSpec::Interval`] (7 days).
pub const MAX_INTERVAL_MINUTES: u32 = 7 * 24 * 60;
/// Maximum number of ordered fallback targets retained per scheduled task (`WO-223`).
pub const MAX_SCHEDULE_FALLBACK_TARGETS: usize = 2;
/// Runtime endpoint filename written beside `workbench.db` when `CoreRuntime` is live.
pub const SCHEDULE_ENDPOINT_FILENAME: &str = "schedule-endpoint.json";
/// Fixed bearer principal identifying the local system scheduler endpoint credential.
pub const SYSTEM_SCHEDULER_PRINCIPAL: &str = "system:scheduler";
/// Synthetic local thread identifier bound to the system scheduler bearer token.
pub const SYSTEM_SCHEDULER_THREAD_ID: &str = "__system_scheduler__";

/// Day of week used in [`ScheduleSpec::Weekly`] and cron / calendar conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleWeekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl ScheduleWeekday {
    pub const ALL: [Self; 7] = [
        Self::Mon,
        Self::Tue,
        Self::Wed,
        Self::Thu,
        Self::Fri,
        Self::Sat,
        Self::Sun,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Mon => "mon",
            Self::Tue => "tue",
            Self::Wed => "wed",
            Self::Thu => "thu",
            Self::Fri => "fri",
            Self::Sat => "sat",
            Self::Sun => "sun",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mon" | "monday" | "1" => Some(Self::Mon),
            "tue" | "tuesday" | "2" => Some(Self::Tue),
            "wed" | "wednesday" | "3" => Some(Self::Wed),
            "thu" | "thursday" | "4" => Some(Self::Thu),
            "fri" | "friday" | "5" => Some(Self::Fri),
            "sat" | "saturday" | "6" => Some(Self::Sat),
            "sun" | "sunday" | "0" | "7" => Some(Self::Sun),
            _ => None,
        }
    }

    /// Standard cron / launchd day-of-week integer (`0 = Sunday, 1 = Monday, ..., 6 = Saturday`).
    pub const fn cron_dow(self) -> u8 {
        match self {
            Self::Sun => 0,
            Self::Mon => 1,
            Self::Tue => 2,
            Self::Wed => 3,
            Self::Thu => 4,
            Self::Fri => 5,
            Self::Sat => 6,
        }
    }

    pub const fn from_cron_dow(dow: u8) -> Option<Self> {
        match dow {
            0 | 7 => Some(Self::Sun),
            1 => Some(Self::Mon),
            2 => Some(Self::Tue),
            3 => Some(Self::Wed),
            4 => Some(Self::Thu),
            5 => Some(Self::Fri),
            6 => Some(Self::Sat),
            _ => None,
        }
    }

    /// Windows Task Scheduler 1.2 XML `<DaysOfWeek>` element tag.
    pub const fn windows_xml_tag(self) -> &'static str {
        match self {
            Self::Mon => "Monday",
            Self::Tue => "Tuesday",
            Self::Wed => "Wednesday",
            Self::Thu => "Thursday",
            Self::Fri => "Friday",
            Self::Sat => "Saturday",
            Self::Sun => "Sunday",
        }
    }

    /// `systemd.time` `OnCalendar=` day abbreviation.
    pub const fn systemd_code(self) -> &'static str {
        match self {
            Self::Mon => "Mon",
            Self::Tue => "Tue",
            Self::Wed => "Wed",
            Self::Thu => "Thu",
            Self::Fri => "Fri",
            Self::Sat => "Sat",
            Self::Sun => "Sun",
        }
    }

    pub const fn zh_short(self) -> &'static str {
        match self {
            Self::Mon => "周一",
            Self::Tue => "周二",
            Self::Wed => "周三",
            Self::Thu => "周四",
            Self::Fri => "周五",
            Self::Sat => "周六",
            Self::Sun => "周日",
        }
    }

    pub const fn zh_char(self) -> &'static str {
        match self {
            Self::Mon => "一",
            Self::Tue => "二",
            Self::Wed => "三",
            Self::Thu => "四",
            Self::Fri => "五",
            Self::Sat => "六",
            Self::Sun => "日",
        }
    }
}

/// Declarative schedule trigger specification persisted in SQLite and translated to OS schedulers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleSpec {
    /// Repeating fixed interval in minutes (`1..=10080`).
    Interval { every_minutes: u32 },
    /// Daily at local `hour:minute`.
    Daily { hour: u8, minute: u8 },
    /// Weekly on one or more `weekdays` at local `hour:minute`.
    Weekly {
        weekdays: Vec<ScheduleWeekday>,
        hour: u8,
        minute: u8,
    },
    /// One-shot trigger at Unix epoch milliseconds `run_at_ms`.
    Once { run_at_ms: i64 },
    /// Standard 5-field cron expression (`min hour dom month dow`) evaluated in local time.
    Cron { expr: String },
}

impl ScheduleSpec {
    pub const fn kind_code(&self) -> &'static str {
        match self {
            Self::Interval { .. } => "interval",
            Self::Daily { .. } => "daily",
            Self::Weekly { .. } => "weekly",
            Self::Once { .. } => "once",
            Self::Cron { .. } => "cron",
        }
    }

    pub const fn is_one_shot(&self) -> bool {
        matches!(self, Self::Once { .. })
    }

    pub const fn creation_origin(&self) -> ThreadCreationOrigin {
        if self.is_one_shot() {
            ThreadCreationOrigin::ScheduledOnce
        } else {
            ThreadCreationOrigin::ScheduledRepeat
        }
    }

    /// Validates and canonicalizes the schedule specification.
    pub fn normalized(&self) -> Result<Self, String> {
        match self {
            Self::Interval { every_minutes } => {
                if *every_minutes < MIN_INTERVAL_MINUTES || *every_minutes > MAX_INTERVAL_MINUTES {
                    return Err(format!(
                        "间隔分钟数须在 {MIN_INTERVAL_MINUTES} 到 {MAX_INTERVAL_MINUTES} 之间"
                    ));
                }
                Ok(Self::Interval {
                    every_minutes: *every_minutes,
                })
            }
            Self::Daily { hour, minute } => {
                if *hour > 23 || *minute > 59 {
                    return Err(format!("每日运行时间无效：{hour:02}:{minute:02}"));
                }
                Ok(Self::Daily {
                    hour: *hour,
                    minute: *minute,
                })
            }
            Self::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                if *hour > 23 || *minute > 59 {
                    return Err(format!("每周运行时间无效：{hour:02}:{minute:02}"));
                }
                let unique: BTreeSet<ScheduleWeekday> = weekdays.iter().copied().collect();
                if unique.is_empty() {
                    return Err("每周任务至少需要选择一个星期".into());
                }
                Ok(Self::Weekly {
                    weekdays: unique.into_iter().collect(),
                    hour: *hour,
                    minute: *minute,
                })
            }
            Self::Once { run_at_ms } => {
                if *run_at_ms <= 0 {
                    return Err("单次任务的执行时间戳必须大于 0".into());
                }
                Ok(Self::Once {
                    run_at_ms: *run_at_ms,
                })
            }
            Self::Cron { expr } => {
                let canonical = expr
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                ParsedCron::parse(&canonical)?;
                Ok(Self::Cron { expr: canonical })
            }
        }
    }
}

/// Pure-Rust standard 5-field cron parser (`minute hour dom month dow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCron {
    pub minutes: BTreeSet<u8>,
    pub hours: BTreeSet<u8>,
    pub days_of_month: BTreeSet<u8>,
    pub months: BTreeSet<u8>,
    pub days_of_week: BTreeSet<u8>,
    pub dom_wildcard: bool,
    pub dow_wildcard: bool,
}

impl ParsedCron {
    pub fn parse(expr: &str) -> Result<Self, String> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(format!(
                "Cron 表达式必须包含 5 个字段（分 时 日 月 周），当前收到 {} 个",
                fields.len()
            ));
        }
        let (minutes, _) = parse_cron_field(fields[0], 0, 59, false, false)?;
        let (hours, _) = parse_cron_field(fields[1], 0, 23, false, false)?;
        let (days_of_month, dom_wildcard) = parse_cron_field(fields[2], 1, 31, false, false)?;
        let (months, _) = parse_cron_field(fields[3], 1, 12, true, false)?;
        let (raw_dow, dow_wildcard) = parse_cron_field(fields[4], 0, 7, false, true)?;
        let mut days_of_week = BTreeSet::new();
        for d in raw_dow {
            days_of_week.insert(if d == 7 { 0 } else { d });
        }
        Ok(Self {
            minutes,
            hours,
            days_of_month,
            months,
            days_of_week,
            dom_wildcard,
            dow_wildcard,
        })
    }

    /// Evaluates Vixie cron match semantics for a local civil date-time.
    pub fn matches(&self, month: u8, day: u8, dow: u8, hour: u8, minute: u8) -> bool {
        if !self.months.contains(&month)
            || !self.hours.contains(&hour)
            || !self.minutes.contains(&minute)
        {
            return false;
        }
        let dom_match = self.days_of_month.contains(&day);
        let dow_match = self.days_of_week.contains(&dow);
        if !self.dom_wildcard && !self.dow_wildcard {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        }
    }
}

fn parse_cron_field(
    raw: &str,
    min_val: u8,
    max_val: u8,
    allow_months: bool,
    allow_weekdays: bool,
) -> Result<(BTreeSet<u8>, bool), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Cron 字段不能为空".into());
    }
    let is_pure_wildcard = trimmed == "*";
    let mut values = BTreeSet::new();

    for segment in trimmed.split(',') {
        let seg = segment.trim();
        if seg.is_empty() {
            return Err(format!("Cron 字段 '{raw}' 包含空片段"));
        }
        let (range_part, step) = if let Some((left, step_str)) = seg.split_once('/') {
            let step_val = step_str
                .trim()
                .parse::<u8>()
                .map_err(|_| format!("Cron 步长无效：'{seg}'"))?;
            if step_val == 0 {
                return Err(format!("Cron 步长不能为 0：'{seg}'"));
            }
            (left.trim(), step_val)
        } else {
            (seg, 1u8)
        };

        let (start, end) = if range_part == "*" {
            (min_val, max_val)
        } else if let Some((lo_s, hi_s)) = range_part.split_once('-') {
            let lo = parse_cron_atom(lo_s, min_val, max_val, allow_months, allow_weekdays)?;
            let hi = parse_cron_atom(hi_s, min_val, max_val, allow_months, allow_weekdays)?;
            if lo > hi {
                return Err(format!("Cron 范围起止倒置：'{seg}'"));
            }
            (lo, hi)
        } else {
            let single =
                parse_cron_atom(range_part, min_val, max_val, allow_months, allow_weekdays)?;
            if seg.contains('/') {
                (single, max_val)
            } else {
                (single, single)
            }
        };

        let mut cur = start;
        while cur <= end {
            values.insert(cur);
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }

    if values.is_empty() {
        return Err(format!("Cron 字段 '{raw}' 未匹配任何值"));
    }
    Ok((values, is_pure_wildcard))
}

fn parse_cron_atom(
    raw: &str,
    min_val: u8,
    max_val: u8,
    allow_months: bool,
    allow_weekdays: bool,
) -> Result<u8, String> {
    let token = raw.trim().to_ascii_uppercase();
    if let Ok(n) = token.parse::<u8>() {
        if n < min_val || n > max_val {
            return Err(format!(
                "Cron 数值 {n} 超出允许范围 [{min_val}..={max_val}]"
            ));
        }
        return Ok(n);
    }
    if allow_months {
        let m = match token.as_str() {
            "JAN" => Some(1),
            "FEB" => Some(2),
            "MAR" => Some(3),
            "APR" => Some(4),
            "MAY" => Some(5),
            "JUN" => Some(6),
            "JUL" => Some(7),
            "AUG" => Some(8),
            "SEP" => Some(9),
            "OCT" => Some(10),
            "NOV" => Some(11),
            "DEC" => Some(12),
            _ => None,
        };
        if let Some(val) = m {
            return Ok(val);
        }
    }
    if allow_weekdays {
        let d = match token.as_str() {
            "SUN" => Some(0),
            "MON" => Some(1),
            "TUE" => Some(2),
            "WED" => Some(3),
            "THU" => Some(4),
            "FRI" => Some(5),
            "SAT" => Some(6),
            _ => None,
        };
        if let Some(val) = d {
            return Ok(val);
        }
    }
    Err(format!("无法解析 Cron 字段值：'{raw}'"))
}

/// Execution status for a single scheduled task run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledRunStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl ScheduledRunStatus {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Some(Self::Running),
            "succeeded" | "success" => Some(Self::Succeeded),
            "failed" | "error" => Some(Self::Failed),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Running => "运行中",
            Self::Succeeded => "成功",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }
}

/// Native OS task scheduler backend managing a scheduled task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsSchedulerKind {
    WindowsSchtasks,
    MacosLaunchd,
    LinuxSystemd,
    LinuxCrontab,
    #[default]
    None,
}

impl OsSchedulerKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::WindowsSchtasks => "windows_schtasks",
            Self::MacosLaunchd => "macos_launchd",
            Self::LinuxSystemd => "linux_systemd",
            Self::LinuxCrontab => "linux_crontab",
            Self::None => "none",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows_schtasks" => Self::WindowsSchtasks,
            "macos_launchd" => Self::MacosLaunchd,
            "linux_systemd" => Self::LinuxSystemd,
            "linux_crontab" => Self::LinuxCrontab,
            _ => Self::None,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::WindowsSchtasks => "Windows 任务计划程序",
            Self::MacosLaunchd => "macOS launchd",
            Self::LinuxSystemd => "Linux systemd 定时器",
            Self::LinuxCrontab => "Linux crontab",
            Self::None => "未绑定系统调度器",
        }
    }
}

/// Bidirectional synchronization state between SQLite and the OS native task scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsSyncState {
    Synced,
    #[default]
    Pending,
    Drift,
    Error,
    Disabled,
}

impl OsSyncState {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Pending => "pending",
            Self::Drift => "drift",
            Self::Error => "error",
            Self::Disabled => "disabled",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "synced" => Self::Synced,
            "drift" => Self::Drift,
            "error" => Self::Error,
            "disabled" => Self::Disabled,
            _ => Self::Pending,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Synced => "系统计划任务已同步",
            Self::Pending => "等待同步系统计划任务",
            Self::Drift => "检测到系统计划任务偏移",
            Self::Error => "系统计划任务同步失败",
            Self::Disabled => "已暂停（已从系统调度移除）",
        }
    }
}

/// One ordered backup execution target used when a scheduled task's primary model fails with a
/// configured fallback trigger (`WO-223`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTaskFallbackTarget {
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

impl ScheduledTaskFallbackTarget {
    pub fn normalized(&self) -> Self {
        Self {
            harness: self.harness,
            model_id: self
                .model_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            thinking_level: self.thinking_level,
        }
    }

    /// Formats a compact human/log reference such as `agy/gemini-4-neon` or `pi/default (high)`.
    pub fn compact_ref(&self) -> String {
        let model = self
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default");
        match self.thinking_level {
            Some(lvl) => format!("{}/{model} ({})", self.harness.code(), lvl.code()),
            None => format!("{}/{model}", self.harness.code()),
        }
    }

    /// Formats the canonical `p4d-cli schedule --fallback` specifier (`harness[:model[:thinking]]`).
    pub fn to_cli_spec(&self) -> String {
        let norm = self.normalized();
        match (norm.model_id.as_deref(), norm.thinking_level) {
            (None, None) => norm.harness.code().to_string(),
            (Some(model), None) => format!("{}:{model}", norm.harness.code()),
            (None, Some(thinking)) => format!("{}::{}", norm.harness.code(), thinking.code()),
            (Some(model), Some(thinking)) => {
                format!("{}:{model}:{}", norm.harness.code(), thinking.code())
            }
        }
    }
}

/// Failure category eligible to trigger automatic model fallback for a scheduled task (`WO-223`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledTaskFallbackTrigger {
    RateLimit,
    QuotaExhausted,
    Unavailable,
    StartupTimeout,
}

impl ScheduledTaskFallbackTrigger {
    pub const ALL: [Self; 4] = [
        Self::RateLimit,
        Self::QuotaExhausted,
        Self::Unavailable,
        Self::StartupTimeout,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Unavailable => "unavailable",
            Self::StartupTimeout => "startup_timeout",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rate_limit" | "rate-limit" | "ratelimit" | "429" => Some(Self::RateLimit),
            "quota_exhausted" | "quota-exhausted" | "quota" => Some(Self::QuotaExhausted),
            "unavailable" | "service_unavailable" | "binary_missing" => Some(Self::Unavailable),
            "startup_timeout" | "startup-timeout" | "timeout" => Some(Self::StartupTimeout),
            _ => None,
        }
    }

    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::RateLimit => "限流 (429)",
            Self::QuotaExhausted => "配额耗尽",
            Self::Unavailable => "服务/引擎不可用",
            Self::StartupTimeout => "启动超时",
        }
    }
}

/// Returns the default 4-item scheduled task fallback trigger list (`WO-223`).
pub fn default_fallback_triggers() -> Vec<ScheduledTaskFallbackTrigger> {
    ScheduledTaskFallbackTrigger::ALL.to_vec()
}

/// Normalizes, deduplicates, strips entries matching `primary`, and truncates fallback targets
/// to at most [`MAX_SCHEDULE_FALLBACK_TARGETS`] (2) levels.
pub fn normalize_fallback_targets(
    primary: &ScheduledTaskFallbackTarget,
    raw: &[ScheduledTaskFallbackTarget],
) -> Vec<ScheduledTaskFallbackTarget> {
    let clean_primary = primary.normalized();
    let mut out = Vec::with_capacity(MAX_SCHEDULE_FALLBACK_TARGETS);
    for candidate in raw {
        let clean = candidate.normalized();
        if clean == clean_primary || out.contains(&clean) {
            continue;
        }
        out.push(clean);
        if out.len() >= MAX_SCHEDULE_FALLBACK_TARGETS {
            break;
        }
    }
    out
}

/// Deduplicates fallback triggers preserving order; empty input falls back to all 4 defaults.
pub fn normalize_fallback_triggers(
    raw: &[ScheduledTaskFallbackTrigger],
) -> Vec<ScheduledTaskFallbackTrigger> {
    let mut out = Vec::new();
    for &trigger in raw {
        if !out.contains(&trigger) {
            out.push(trigger);
        }
    }
    if out.is_empty() {
        default_fallback_triggers()
    } else {
        out
    }
}

/// Parses a `p4d-cli schedule --fallback <harness[:model[:thinking]]>` specifier.
pub fn parse_fallback_target_cli_spec(raw: &str) -> Result<ScheduledTaskFallbackTarget, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("回退目标不能为空（格式：harness[:model[:thinking]]）".into());
    }
    let (harness_raw, rest) = match trimmed.split_once(':') {
        Some((h, r)) => (h.trim(), Some(r)),
        None => (trimmed, None),
    };
    let harness = HarnessKind::from_code(harness_raw).ok_or_else(|| {
        format!("回退目标中的引擎无效：'{harness_raw}'（可选 codex / pi / agy）")
    })?;
    let Some(rest) = rest else {
        return Ok(ScheduledTaskFallbackTarget {
            harness,
            model_id: None,
            thinking_level: None,
        });
    };
    let (model_id, thinking_level) = if let Some((model_part, thinking_part)) = rest.rsplit_once(':')
    {
        let model = model_part.trim();
        let thinking = thinking_part.trim();
        let parsed_thinking = if thinking.is_empty() {
            None
        } else {
            Some(ThinkingLevel::from_code(thinking).ok_or_else(|| {
                format!(
                    "回退目标中的思考强度无效：'{thinking}'（可选 off/minimal/low/medium/high/xhigh/max/ultra）"
                )
            })?)
        };
        (
            (!model.is_empty()).then(|| model.to_string()),
            parsed_thinking,
        )
    } else {
        let model = rest.trim();
        ((!model.is_empty()).then(|| model.to_string()), None)
    };
    Ok(ScheduledTaskFallbackTarget {
        harness,
        model_id,
        thinking_level,
    })
}

/// Parses a comma-separated `--fallback-on` trigger list.
pub fn parse_fallback_triggers_csv(raw: &str) -> Result<Vec<ScheduledTaskFallbackTrigger>, String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let trigger = ScheduledTaskFallbackTrigger::from_code(token).ok_or_else(|| {
            format!(
                "无效的回退触发条件：'{token}'（可选 rate_limit,quota_exhausted,unavailable,startup_timeout）"
            )
        })?;
        if !out.contains(&trigger) {
            out.push(trigger);
        }
    }
    if out.is_empty() {
        return Err(
            "--fallback-on 至少需要指定一个触发条件（rate_limit,quota_exhausted,unavailable,startup_timeout）"
                .into(),
        );
    }
    Ok(out)
}

/// Input payload used to create or update a persisted scheduled task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTaskDraft {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub workspace_id: String,
    pub name: String,
    pub prompt: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub fallback_models: Vec<ScheduledTaskFallbackTarget>,
    #[serde(default = "default_fallback_triggers")]
    pub fallback_triggers: Vec<ScheduledTaskFallbackTrigger>,
    pub spec: ScheduleSpec,
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
}

const fn default_enabled_true() -> bool {
    true
}

/// Validates that a user-supplied scheduled task ID strictly matches `[A-Za-z0-9_-]{1,64}` so
/// OS scheduler names, plist labels, systemd units, and CLI flags never require lossy escaping.
pub fn is_valid_schedule_task_id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl ScheduledTaskDraft {
    pub fn normalized(&self) -> Result<Self, String> {
        let workspace_id = self.workspace_id.trim().to_string();
        if workspace_id.is_empty() {
            return Err("定时任务必须绑定一个工作区".into());
        }
        let name = self.name.replace(['\r', '\n'], " ").trim().to_string();
        if name.is_empty() {
            return Err("定时任务名称不能为空".into());
        }
        let prompt = self.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("定时任务提示词不能为空".into());
        }
        let spec = self.spec.normalized()?;
        let id = match self
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw_id) => {
                if !is_valid_schedule_task_id(raw_id) {
                    return Err(
                        "定时任务 ID 仅允许 1-64 位 ASCII 字母、数字、下划线或连字符".into(),
                    );
                }
                Some(raw_id.to_string())
            }
            None => None,
        };
        let model_id = self
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let permission_mode = self
            .permission_mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let primary = ScheduledTaskFallbackTarget {
            harness: self.harness,
            model_id: model_id.clone(),
            thinking_level: self.thinking_level,
        };
        let fallback_models = normalize_fallback_targets(&primary, &self.fallback_models);
        let fallback_triggers = normalize_fallback_triggers(&self.fallback_triggers);
        Ok(Self {
            id,
            workspace_id,
            name,
            prompt,
            harness: self.harness,
            model_id,
            thinking_level: self.thinking_level,
            permission_mode,
            fallback_models,
            fallback_triggers,
            spec,
            enabled: self.enabled,
        })
    }
}

/// Authoritative scheduled task definition & latest runtime/sync projection stored in SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTaskRecord {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub prompt: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub fallback_models: Vec<ScheduledTaskFallbackTarget>,
    #[serde(default = "default_fallback_triggers")]
    pub fallback_triggers: Vec<ScheduledTaskFallbackTrigger>,
    pub spec: ScheduleSpec,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_status: Option<ScheduledRunStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result_summary: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub os_scheduler_backend: OsSchedulerKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_scheduler_task_id: Option<String>,
    #[serde(default)]
    pub os_sync_state: OsSyncState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_sync_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_synced_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl ScheduledTaskRecord {
    pub const fn is_last_run_failed(&self) -> bool {
        matches!(self.last_run_status, Some(ScheduledRunStatus::Failed))
    }

    pub const fn is_running(&self) -> bool {
        matches!(self.last_run_status, Some(ScheduledRunStatus::Running))
    }

    /// Returns `true` when the task's latest execution finished cleanly (or has not failed) and
    /// MUST stay completely silent in the UI (zero unread dots, zero bold, zero notifications).
    pub const fn is_silent_healthy(&self) -> bool {
        !self.is_last_run_failed() && !matches!(self.os_sync_state, OsSyncState::Error)
    }

    pub fn failure_reason_summary(&self) -> Option<&str> {
        if self.is_last_run_failed() {
            self.last_error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(Some("最近一次定时执行失败，请检查执行会话日志"))
        } else {
            None
        }
    }

    /// Returns the ordered execution attempt queue: `[primary] + normalized fallback_models`.
    pub fn execution_candidates(&self) -> Vec<ScheduledTaskFallbackTarget> {
        let primary = ScheduledTaskFallbackTarget {
            harness: self.harness,
            model_id: self.model_id.clone(),
            thinking_level: self.thinking_level,
        }
        .normalized();
        let mut queue = Vec::with_capacity(1 + MAX_SCHEDULE_FALLBACK_TARGETS);
        queue.push(primary.clone());
        queue.extend(normalize_fallback_targets(&primary, &self.fallback_models));
        queue
    }

    /// Returns the normalized non-empty set of triggers enabled for model fallback.
    pub fn effective_fallback_triggers(&self) -> Vec<ScheduledTaskFallbackTrigger> {
        normalize_fallback_triggers(&self.fallback_triggers)
    }
}

/// One persisted execution attempt of a [`ScheduledTaskRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTaskRunRecord {
    pub run_id: String,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub trigger_source: String,
    pub status: ScheduledRunStatus,
    pub started_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    /// OS process ID that launched and owns this execution attempt (used to avoid misclassifying
    /// active runs from other live processes as crashed during startup recovery, `WO-159`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
}

/// Summary report emitted after bidirectional SQLite <-> OS scheduler synchronization.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScheduledTaskSyncReport {
    pub backend: OsSchedulerKind,
    pub checked: usize,
    pub registered: usize,
    pub removed: usize,
    pub orphans_removed: usize,
    #[serde(default)]
    pub drifted: usize,
    pub errors: Vec<String>,
}

/// Private local endpoint descriptor written by a running `CoreRuntime` so `p4d-cli schedule
/// trigger` can route to the live desktop app when open and fall back to headless execution when
/// closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleEndpointFile {
    pub pid: u32,
    pub pipe_name: String,
    pub token: String,
    pub db_path: String,
    pub started_at_ms: i64,
    /// SQLite schema version spoken by the hosting desktop instance (`WO-160`).
    /// Legacy v22 instances omit this field (`None`, treated as `<= 22`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<i64>,
}

/// Resolves the sibling `schedule-endpoint.json` path next to `db_path`.
pub fn schedule_endpoint_path_for_db(db_path: &Path) -> PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(SCHEDULE_ENDPOINT_FILENAME)
}

/// Atomically writes `endpoint` to `path` with owner-only permissions on Unix.
pub fn write_schedule_endpoint_file(
    path: &Path,
    endpoint: &ScheduleEndpointFile,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let payload = serde_json::to_vec_pretty(endpoint)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        f.write_all(&payload)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp_path, &payload)?;
    }
    match std::fs::rename(&tmp_path, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = std::fs::remove_file(path);
            let res = std::fs::rename(&tmp_path, path);
            if res.is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
            res
        }
    }
}

/// Reads and parses a previously written `schedule-endpoint.json` if present and well-formed.
pub fn read_schedule_endpoint_file(path: &Path) -> Option<ScheduleEndpointFile> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: ScheduleEndpointFile = serde_json::from_str(&raw).ok()?;
    if parsed.pipe_name.trim().is_empty() || parsed.token.trim().is_empty() {
        return None;
    }
    Some(parsed)
}

/// Reads `schedule-endpoint.json` and verifies that its owner desktop PID is still alive so stale
/// endpoint files left behind after an unclean crash are ignored immediately (`WO-159`).
pub fn read_live_schedule_endpoint_file(path: &Path) -> Option<ScheduleEndpointFile> {
    let parsed = read_schedule_endpoint_file(path)?;
    if parsed.pid == 0 || !crate::process::is_process_alive(parsed.pid) {
        return None;
    }
    Some(parsed)
}

/// Removes `path` only if its recorded `pid` matches `owner_pid`, avoiding races with a newer
/// `CoreRuntime` instance.
pub fn remove_schedule_endpoint_file_if_owned(path: &Path, owner_pid: u32) {
    if let Some(existing) = read_schedule_endpoint_file(path)
        && existing.pid == owner_pid
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Sanitizes a scheduled task ID into a safe identifier (`[A-Za-z0-9_-]`, max 64 chars) suitable
/// for OS scheduler task names, launchd labels, systemd unit names, and filenames.
pub fn sanitize_schedule_task_token(task_id: &str) -> String {
    let mut out = String::with_capacity(task_id.len().min(64));
    for ch in task_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "task".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Howard Hinnant civil-date conversion: days since `1970-01-01` -> `(year, month 1..=12, day 1..=31)`.
pub fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    (year, m, d)
}

/// Howard Hinnant inverse civil-date conversion: `(year, month 1..=12, day 1..=31)` -> days since `1970-01-01`.
pub fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Returns the Gregorian weekday for `days` since `1970-01-01` (which was a Thursday).
pub fn weekday_from_days(days: i64) -> ScheduleWeekday {
    let dow = (days + 4).rem_euclid(7) as u8;
    ScheduleWeekday::from_cron_dow(dow).unwrap_or(ScheduleWeekday::Thu)
}

/// Converts `(year, month, day, hour, minute)` in a fixed `tz_offset_minutes` offset to UTC epoch ms.
pub fn local_civil_to_epoch_ms(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    tz_offset_minutes: i32,
) -> i64 {
    let days = days_from_civil(year, month, day);
    let local_secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60;
    let utc_secs = local_secs - i64::from(tz_offset_minutes) * 60;
    utc_secs * 1000
}

/// Decomposes UTC `epoch_ms` into local civil components `(year, month, day, hour, minute, second, days)`
/// under `tz_offset_minutes`.
pub fn epoch_ms_to_local_parts(
    epoch_ms: i64,
    tz_offset_minutes: i32,
) -> (i32, u32, u32, u32, u32, u32, i64) {
    let local_secs = epoch_ms.div_euclid(1000) + i64::from(tz_offset_minutes) * 60;
    let days = local_secs.div_euclid(86_400);
    let sod = local_secs.rem_euclid(86_400);
    let hour = (sod / 3600) as u32;
    let minute = ((sod % 3600) / 60) as u32;
    let second = (sod % 60) as u32;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute, second, days)
}

/// Resolves the host OS's local timezone offset in minutes relative to UTC at `epoch_ms`
/// (e.g. `+480` for UTC+8, `-300` for UTC-5).
pub fn local_tz_offset_minutes_at(epoch_ms: i64) -> i32 {
    let Some((ly, lm, ld, lh, lmin)) = crate::store::local_calendar_parts_for_epoch_ms(epoch_ms)
    else {
        return 0;
    };
    let utc_secs = epoch_ms.div_euclid(1000);
    let utc_min_floor = utc_secs.div_euclid(60);
    let local_days = days_from_civil(ly, lm, ld);
    let local_min = local_days * 1440 + i64::from(lh) * 60 + i64::from(lmin);
    (local_min - utc_min_floor).clamp(-14 * 60, 14 * 60) as i32
}

/// Computes the next scheduled execution timestamp (UTC epoch ms) strictly after `now_ms`.
///
/// Pure function taking explicit `tz_offset_minutes` so unit tests are 100% deterministic
/// regardless of the runner machine's local timezone.
pub fn compute_next_run_at_ms(
    spec: &ScheduleSpec,
    now_ms: i64,
    last_run_at_ms: Option<i64>,
    tz_offset_minutes: i32,
) -> Option<i64> {
    let normalized = spec.normalized().ok()?;
    match normalized {
        ScheduleSpec::Interval { every_minutes } => {
            let interval_ms = i64::from(every_minutes) * 60_000;
            if let Some(last) = last_run_at_ms
                && last > 0
            {
                if last + interval_ms > now_ms {
                    return Some(last + interval_ms);
                }
                let elapsed = now_ms.saturating_sub(last);
                let steps = (elapsed / interval_ms) + 1;
                return Some(last.saturating_add(steps.saturating_mul(interval_ms)));
            }
            Some(now_ms.saturating_add(interval_ms))
        }
        ScheduleSpec::Daily { hour, minute } => {
            let (y, m, d, _, _, _, days) = epoch_ms_to_local_parts(now_ms, tz_offset_minutes);
            let today_candidate = local_civil_to_epoch_ms(
                y,
                m,
                d,
                u32::from(hour),
                u32::from(minute),
                tz_offset_minutes,
            );
            if today_candidate > now_ms {
                Some(today_candidate)
            } else {
                let (ny, nm, nd) = civil_from_days(days + 1);
                Some(local_civil_to_epoch_ms(
                    ny,
                    nm,
                    nd,
                    u32::from(hour),
                    u32::from(minute),
                    tz_offset_minutes,
                ))
            }
        }
        ScheduleSpec::Weekly {
            weekdays,
            hour,
            minute,
        } => {
            let (_, _, _, _, _, _, base_days) = epoch_ms_to_local_parts(now_ms, tz_offset_minutes);
            for offset in 0..=8 {
                let day_num = base_days + offset;
                let wd = weekday_from_days(day_num);
                if !weekdays.contains(&wd) {
                    continue;
                }
                let (y, m, d) = civil_from_days(day_num);
                let candidate = local_civil_to_epoch_ms(
                    y,
                    m,
                    d,
                    u32::from(hour),
                    u32::from(minute),
                    tz_offset_minutes,
                );
                if candidate > now_ms {
                    return Some(candidate);
                }
            }
            None
        }
        ScheduleSpec::Once { run_at_ms } => {
            if let Some(last) = last_run_at_ms
                && last >= run_at_ms
            {
                return None;
            }
            (run_at_ms > now_ms).then_some(run_at_ms)
        }
        ScheduleSpec::Cron { expr } => {
            let parsed = ParsedCron::parse(&expr).ok()?;
            compute_next_cron_run_at_ms(&parsed, now_ms, tz_offset_minutes)
        }
    }
}

fn compute_next_cron_run_at_ms(
    cron: &ParsedCron,
    now_ms: i64,
    tz_offset_minutes: i32,
) -> Option<i64> {
    // Advance to the start of the next whole minute strictly greater than `now_ms`.
    let start_epoch_ms = ((now_ms.div_euclid(60_000)) + 1) * 60_000;
    let (_, _, _, start_h, start_min, _, start_days) =
        epoch_ms_to_local_parts(start_epoch_ms, tz_offset_minutes);

    // Search up to 4 years + 2 days (covers Feb 29 leap years).
    let max_days = 366 * 4 + 2;
    for day_offset in 0..=max_days {
        let day_num = start_days + day_offset;
        let (year, month, day) = civil_from_days(day_num);
        let month_u8 = month as u8;
        let day_u8 = day as u8;
        if !cron.months.contains(&month_u8) {
            continue;
        }
        let dow = weekday_from_days(day_num).cron_dow();
        let dom_match = cron.days_of_month.contains(&day_u8);
        let dow_match = cron.days_of_week.contains(&dow);
        let day_ok = if !cron.dom_wildcard && !cron.dow_wildcard {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        };
        if !day_ok {
            continue;
        }

        let min_hour = if day_offset == 0 { start_h as u8 } else { 0 };
        for &hour in &cron.hours {
            if hour < min_hour {
                continue;
            }
            let min_minute = if day_offset == 0 && hour == start_h as u8 {
                start_min as u8
            } else {
                0
            };
            if let Some(&minute) = cron.minutes.range(min_minute..).next() {
                let ts = local_civil_to_epoch_ms(
                    year,
                    month,
                    day,
                    u32::from(hour),
                    u32::from(minute),
                    tz_offset_minutes,
                );
                if ts > now_ms {
                    return Some(ts);
                }
            }
        }
    }
    None
}

/// Formats the compact, restrained trailing next-run label shown on normal/idle scheduled task
/// rows (e.g. `"下次 09:00"`, `"2h 后"`, `"15m 后"`, `"明天 09:00"`, `"已暂停"`).
pub fn format_next_run_compact(
    next_run_at_ms: Option<i64>,
    enabled: bool,
    now_ms: i64,
    tz_offset_minutes: i32,
) -> String {
    if !enabled {
        return "已暂停".to_string();
    }
    let Some(next_ms) = next_run_at_ms else {
        return "已结束".to_string();
    };
    let delta_ms = next_ms.saturating_sub(now_ms);
    if delta_ms <= 60_000 {
        return "即将运行".to_string();
    }
    if delta_ms < 60 * 60_000 {
        let mins = ((delta_ms + 59_999) / 60_000).max(1);
        return format!("{mins}m 后");
    }
    if delta_ms < 6 * 3_600_000 {
        let hours = (delta_ms / 3_600_000).max(1);
        return format!("{hours}h 后");
    }

    let (_, nm, nd, nh, nmin, _, next_days) =
        epoch_ms_to_local_parts(next_ms, tz_offset_minutes);
    let (_, _, _, _, _, _, now_days) = epoch_ms_to_local_parts(now_ms, tz_offset_minutes);
    let day_diff = next_days - now_days;
    if day_diff <= 0 {
        format!("下次 {nh:02}:{nmin:02}")
    } else if day_diff == 1 {
        format!("明天 {nh:02}:{nmin:02}")
    } else if day_diff < 7 {
        let wd = weekday_from_days(next_days).zh_short();
        format!("{wd} {nh:02}:{nmin:02}")
    } else {
        format!("{nm:02}-{nd:02} {nh:02}:{nmin:02}")
    }
}

/// Computes up to `limit` upcoming scheduled execution timestamps (UTC epoch ms) strictly after
/// `now_ms`. `Once` yields at most 1 future timestamp; repeating specs advance step-by-step.
pub fn compute_upcoming_runs_at_ms(
    spec: &ScheduleSpec,
    now_ms: i64,
    last_run_at_ms: Option<i64>,
    tz_offset_minutes: i32,
    limit: usize,
) -> Vec<i64> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(normalized) = spec.normalized() else {
        return Vec::new();
    };
    if normalized.is_one_shot() {
        return compute_next_run_at_ms(&normalized, now_ms, last_run_at_ms, tz_offset_minutes)
            .into_iter()
            .collect();
    }
    let mut out = Vec::with_capacity(limit.min(32));
    let mut cursor = now_ms;
    let mut prev_last = last_run_at_ms;
    for _ in 0..limit {
        let Some(next) = compute_next_run_at_ms(&normalized, cursor, prev_last, tz_offset_minutes)
        else {
            break;
        };
        if next <= cursor {
            break;
        }
        out.push(next);
        cursor = next;
        prev_last = Some(next);
    }
    out
}

/// Validates a [`ScheduleSpec`] strictly for save/create operations, rejecting past `Once`
/// timestamps, out-of-range `Interval`, empty `Weekly`, invalid time components, and unsolvable
/// `Cron` expressions (such as `0 9 31 2 *`).
pub fn validate_schedule_spec_for_save(
    spec: &ScheduleSpec,
    now_ms: i64,
    tz_offset_minutes: i32,
) -> Result<ScheduleSpec, String> {
    let clean = spec.normalized()?;
    if let ScheduleSpec::Once { run_at_ms } = clean
        && run_at_ms <= now_ms
    {
        return Err("单次任务的执行时间必须晚于当前时间".into());
    }
    if compute_next_run_at_ms(&clean, now_ms, None, tz_offset_minutes).is_none() {
        return match clean {
            ScheduleSpec::Cron { ref expr } => Err(format!(
                "Cron 表达式「{expr}」在未来 4 年内无有效触发时间（请检查日期/月份组合）"
            )),
            ScheduleSpec::Once { .. } => Err("单次任务的执行时间必须晚于当前时间".into()),
            _ => Err("无法计算该调度规则的下次执行时间".into()),
        };
    }
    Ok(clean)
}

/// Validates a real Gregorian calendar date (rejecting impossible dates such as `2027-02-29`).
pub fn validate_civil_date(year: i32, month: u32, day: u32) -> Result<(), String> {
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(format!("日期无效：{year:04}-{month:02}-{day:02}"));
    }
    let days = days_from_civil(year, month, day);
    let (cy, cm, cd) = civil_from_days(days);
    if (cy, cm, cd) != (year, month, day) {
        return Err(format!("日期不存在：{year:04}-{month:02}-{day:02}"));
    }
    Ok(())
}

/// Parses `HH:MM` (24-hour clock) into `(hour, minute)`.
pub fn parse_hh_mm(raw: &str) -> Result<(u8, u8), String> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed
        .split_once(':')
        .ok_or_else(|| format!("时间格式须为 HH:MM，当前收到 '{raw}'"))?;
    let hour = h_str
        .trim()
        .parse::<u8>()
        .map_err(|_| format!("时间小时数无效：'{raw}'"))?;
    let minute = m_str
        .trim()
        .parse::<u8>()
        .map_err(|_| format!("时间分钟数无效：'{raw}'"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("时间超出范围（00:00-23:59）：'{raw}'"));
    }
    Ok((hour, minute))
}

/// Parses a local date-time string (`YYYY-MM-DD HH:MM` or `YYYY-MM-DDTHH:MM[:SS]`) under
/// `tz_offset_minutes` into UTC epoch milliseconds, strictly rejecting impossible calendar dates.
pub fn parse_local_datetime_to_epoch_ms(
    raw: &str,
    tz_offset_minutes: i32,
) -> Result<i64, String> {
    let trimmed = raw.trim();
    let (date_part, time_part) = trimmed
        .split_once(' ')
        .or_else(|| trimmed.split_once('T'))
        .or_else(|| trimmed.split_once('t'))
        .or_else(|| trimmed.split_once('_'))
        .ok_or_else(|| format!("单次时间格式须为 YYYY-MM-DD HH:MM，当前收到 '{raw}'"))?;
    let date_parts: Vec<&str> = date_part.trim().split('-').collect();
    if date_parts.len() != 3 {
        return Err(format!("日期格式须为 YYYY-MM-DD，当前收到 '{date_part}'"));
    }
    let year = date_parts[0]
        .parse::<i32>()
        .map_err(|_| format!("年份无效：'{date_part}'"))?;
    let month = date_parts[1]
        .parse::<u32>()
        .map_err(|_| format!("月份无效：'{date_part}'"))?;
    let day = date_parts[2]
        .parse::<u32>()
        .map_err(|_| format!("日期无效：'{date_part}'"))?;
    validate_civil_date(year, month, day)?;

    let time_trimmed = time_part.trim();
    let time_parts: Vec<&str> = time_trimmed.split(':').collect();
    if time_parts.len() != 2 && time_parts.len() != 3 {
        return Err(format!("时间格式须为 HH:MM，当前收到 '{time_trimmed}'"));
    }
    let hour = time_parts[0]
        .parse::<u32>()
        .map_err(|_| format!("小时无效：'{time_trimmed}'"))?;
    let minute = time_parts[1]
        .parse::<u32>()
        .map_err(|_| format!("分钟无效：'{time_trimmed}'"))?;
    let second = if time_parts.len() == 3 {
        time_parts[2]
            .parse::<u32>()
            .map_err(|_| format!("秒数无效：'{time_trimmed}'"))?
    } else {
        0
    };
    if hour > 23 || minute > 59 || second > 59 {
        return Err(format!("时间超出范围：'{time_trimmed}'"));
    }
    Ok(local_civil_to_epoch_ms(year, month, day, hour, minute, tz_offset_minutes)
        + i64::from(second) * 1000)
}

/// Parses an interval specifier such as `15m`, `2h`, `1d` (or plain minutes) into minutes
/// bounded by `[MIN_INTERVAL_MINUTES..=MAX_INTERVAL_MINUTES]`.
pub fn parse_every_duration_minutes(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("间隔不能为空（示例：15m / 2h / 1d）".into());
    }
    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let num_str = &trimmed[..split_idx];
    let unit = trimmed[split_idx..].trim();
    let value = num_str
        .parse::<u32>()
        .map_err(|_| format!("无效的间隔数值：'{raw}'（示例：15m / 2h / 1d）"))?;
    let mult: u32 = match unit {
        "" | "m" | "min" | "mins" | "minute" | "minutes" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60,
        "d" | "day" | "days" => 1440,
        other => {
            return Err(format!(
                "无效的间隔单位：'{other}'（仅支持 m / h / d，示例：15m / 2h / 1d）"
            ));
        }
    };
    let minutes = value
        .checked_mul(mult)
        .ok_or_else(|| format!("间隔数值过大：'{raw}'"))?;
    if !(MIN_INTERVAL_MINUTES..=MAX_INTERVAL_MINUTES).contains(&minutes) {
        return Err(format!(
            "间隔分钟数须在 {MIN_INTERVAL_MINUTES} 到 {MAX_INTERVAL_MINUTES} 之间（当前 {minutes} 分钟）"
        ));
    }
    Ok(minutes)
}

/// Parses a comma-separated weekday list (e.g. `mon,wed,fri`) into sorted unique weekdays.
pub fn parse_weekdays_csv(raw: &str) -> Result<Vec<ScheduleWeekday>, String> {
    let mut set = BTreeSet::new();
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        let wd = ScheduleWeekday::from_code(token).ok_or_else(|| {
            format!("无法识别星期 '{token}'（可选 mon,tue,wed,thu,fri,sat,sun）")
        })?;
        set.insert(wd);
    }
    if set.is_empty() {
        return Err("每周任务至少需要选择一个星期".into());
    }
    Ok(set.into_iter().collect())
}

/// Derives a concise task name (collapsed whitespace, <=24 scalar characters) from the first
/// non-empty line of `prompt`.
pub fn derive_scheduled_task_name_from_prompt(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("定时任务");
    let collapsed = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return "定时任务".to_string();
    }
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= 24 {
            break;
        }
        out.push(ch);
    }
    out
}

/// Target shell syntax for [`format_scheduled_task_cli_command`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CliShellKind {
    PowerShell,
    Bash,
}

fn quote_cli_arg(value: &str, shell: CliShellKind) -> String {
    let is_simple = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':')
        });
    if is_simple {
        return value.to_string();
    }
    match shell {
        CliShellKind::PowerShell => {
            if value.contains('\n') || value.contains('\r') || value.contains('\t') {
                let mut out = String::with_capacity(value.len() + 8);
                out.push('"');
                for ch in value.chars() {
                    match ch {
                        '`' => out.push_str("``"),
                        '"' => out.push_str("`\""),
                        '$' => out.push_str("`$"),
                        '\r' => out.push_str("`r"),
                        '\n' => out.push_str("`n"),
                        '\t' => out.push_str("`t"),
                        other => out.push(other),
                    }
                }
                out.push('"');
                out
            } else {
                format!("'{}'", value.replace('\'', "''"))
            }
        }
        CliShellKind::Bash => {
            if value.contains('\n') || value.contains('\r') || value.contains('\t') {
                let mut out = String::with_capacity(value.len() + 8);
                out.push_str("$'");
                for ch in value.chars() {
                    match ch {
                        '\\' => out.push_str("\\\\"),
                        '\'' => out.push_str("\\'"),
                        '\r' => out.push_str("\\r"),
                        '\n' => out.push_str("\\n"),
                        '\t' => out.push_str("\\t"),
                        other => out.push(other),
                    }
                }
                out.push('\'');
                out
            } else {
                format!("'{}'", value.replace('\'', "'\\''"))
            }
        }
    }
}

/// Formats an executable `p4d-cli schedule create` / `update` command equivalent to `draft`,
/// using the local host timezone for `Once` schedules.
pub fn format_scheduled_task_cli_command(
    draft: &ScheduledTaskDraft,
    editing_task_id: Option<&str>,
    shell: CliShellKind,
) -> String {
    let tz = match draft.spec {
        ScheduleSpec::Once { run_at_ms } => local_tz_offset_minutes_at(run_at_ms),
        _ => 0,
    };
    format_scheduled_task_cli_command_with_tz(draft, editing_task_id, shell, tz)
}

/// Deterministic timezone variant of [`format_scheduled_task_cli_command`] for unit tests.
pub fn format_scheduled_task_cli_command_with_tz(
    draft: &ScheduledTaskDraft,
    editing_task_id: Option<&str>,
    shell: CliShellKind,
    tz_offset_minutes: i32,
) -> String {
    let mut parts: Vec<String> = vec!["p4d-cli".into(), "schedule".into()];
    let edit_id = editing_task_id
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(task_id) = edit_id {
        parts.push("update".into());
        parts.push("--task-id".into());
        parts.push(quote_cli_arg(task_id, shell));
    } else {
        parts.push("create".into());
    }

    let ws = draft.workspace_id.trim();
    if !ws.is_empty() {
        parts.push("--workspace".into());
        parts.push(quote_cli_arg(ws, shell));
    }
    let name = draft.name.replace(['\r', '\n'], " ");
    let name = name.trim();
    if !name.is_empty() {
        parts.push("--name".into());
        parts.push(quote_cli_arg(name, shell));
    }
    let prompt = draft.prompt.trim();
    if !prompt.is_empty() {
        parts.push("--prompt".into());
        parts.push(quote_cli_arg(prompt, shell));
    }

    match &draft.spec {
        ScheduleSpec::Daily { hour, minute } => {
            parts.push("--daily".into());
            parts.push(format!("{hour:02}:{minute:02}"));
        }
        ScheduleSpec::Weekly {
            weekdays,
            hour,
            minute,
        } => {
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
            if unique.len() == 7 {
                parts.push("--daily".into());
                parts.push(format!("{hour:02}:{minute:02}"));
            } else if unique == workdays {
                parts.push("--workdays".into());
                parts.push(format!("{hour:02}:{minute:02}"));
            } else {
                let csv = unique
                    .iter()
                    .map(|d| d.code())
                    .collect::<Vec<_>>()
                    .join(",");
                parts.push("--weekly".into());
                parts.push(quote_cli_arg(&csv, shell));
                parts.push("--at".into());
                parts.push(format!("{hour:02}:{minute:02}"));
            }
        }
        ScheduleSpec::Interval { every_minutes } => {
            let dur = if *every_minutes >= 1440 && *every_minutes % 1440 == 0 {
                format!("{}d", every_minutes / 1440)
            } else if *every_minutes >= 60 && *every_minutes % 60 == 0 {
                format!("{}h", every_minutes / 60)
            } else {
                format!("{every_minutes}m")
            };
            parts.push("--every".into());
            parts.push(dur);
        }
        ScheduleSpec::Once { run_at_ms } => {
            let (y, m, d, hh, mm, _, _) =
                epoch_ms_to_local_parts(*run_at_ms, tz_offset_minutes);
            parts.push("--once".into());
            parts.push(quote_cli_arg(&format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}"), shell));
        }
        ScheduleSpec::Cron { expr } => {
            let canonical = expr.split_whitespace().collect::<Vec<_>>().join(" ");
            parts.push("--cron".into());
            parts.push(quote_cli_arg(&canonical, shell));
        }
    }

    parts.push("--harness".into());
    parts.push(draft.harness.code().to_string());
    if let Some(model) = draft
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push("--model".into());
        parts.push(quote_cli_arg(model, shell));
    } else if edit_id.is_some() {
        parts.push("--clear-model".into());
    }
    if let Some(thinking) = draft.thinking_level {
        parts.push("--thinking".into());
        parts.push(thinking.code().to_string());
    } else if edit_id.is_some() {
        parts.push("--clear-thinking".into());
    }
    if let Some(perm) = draft
        .permission_mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push("--permission".into());
        parts.push(quote_cli_arg(perm, shell));
    } else if edit_id.is_some() {
        parts.push("--clear-permission".into());
    }

    let primary = ScheduledTaskFallbackTarget {
        harness: draft.harness,
        model_id: draft.model_id.clone(),
        thinking_level: draft.thinking_level,
    };
    let clean_fallbacks = normalize_fallback_targets(&primary, &draft.fallback_models);
    if clean_fallbacks.is_empty() {
        if edit_id.is_some() {
            parts.push("--clear-fallbacks".into());
        }
    } else {
        for fb in &clean_fallbacks {
            parts.push("--fallback".into());
            parts.push(quote_cli_arg(&fb.to_cli_spec(), shell));
        }
    }

    let clean_triggers = normalize_fallback_triggers(&draft.fallback_triggers);
    let emit_fallback_on = if edit_id.is_some() {
        !clean_fallbacks.is_empty() || !draft.fallback_triggers.is_empty()
    } else {
        !clean_fallbacks.is_empty() && clean_triggers != default_fallback_triggers()
    };
    if emit_fallback_on {
        let csv = clean_triggers
            .iter()
            .map(|t| t.code())
            .collect::<Vec<_>>()
            .join(",");
        parts.push("--fallback-on".into());
        parts.push(quote_cli_arg(&csv, shell));
    }

    if !draft.enabled {
        parts.push("--disabled".into());
    } else if edit_id.is_some() {
        parts.push("--enabled".into());
    }

    parts.join(" ")
}

/// Formats a human-readable Chinese summary of a [`ScheduleSpec`].
pub fn format_schedule_spec_summary(spec: &ScheduleSpec, tz_offset_minutes: i32) -> String {
    match spec {
        ScheduleSpec::Interval { every_minutes } => {
            if *every_minutes >= 1440 && *every_minutes % 1440 == 0 {
                format!("每 {} 天", every_minutes / 1440)
            } else if *every_minutes >= 60 && *every_minutes % 60 == 0 {
                format!("每 {} 小时", every_minutes / 60)
            } else {
                format!("每 {every_minutes} 分钟")
            }
        }
        ScheduleSpec::Daily { hour, minute } => format!("每天 {hour:02}:{minute:02}"),
        ScheduleSpec::Weekly {
            weekdays,
            hour,
            minute,
        } => {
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
            let weekend: BTreeSet<ScheduleWeekday> =
                [ScheduleWeekday::Sat, ScheduleWeekday::Sun]
                    .into_iter()
                    .collect();
            if unique.len() == 7 {
                format!("每天 {hour:02}:{minute:02}")
            } else if unique == workdays {
                format!("每个工作日 {hour:02}:{minute:02}")
            } else if unique == weekend {
                format!("每个周末 {hour:02}:{minute:02}")
            } else {
                let days = unique
                    .iter()
                    .map(|d| d.zh_char())
                    .collect::<Vec<_>>()
                    .join("、");
                format!("每周{days} {hour:02}:{minute:02}")
            }
        }
        ScheduleSpec::Once { run_at_ms } => {
            let (y, m, d, hh, mm, _, _) =
                epoch_ms_to_local_parts(*run_at_ms, tz_offset_minutes);
            format!("单次 {y:04}-{m:02}-{d:02} {hh:02}:{mm:02}")
        }
        ScheduleSpec::Cron { expr } => match ParsedCron::parse(expr) {
            Ok(parsed) if !parsed.dom_wildcard && !parsed.dow_wildcard => {
                format!("Cron {expr}（日期或星期满足任一即触发）")
            }
            _ => format!("Cron {expr}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UTC8: i32 = 8 * 60;

    #[test]
    fn civil_days_roundtrip_handles_leap_years_and_boundaries() {
        let cases = [
            (1970, 1, 1, ScheduleWeekday::Thu),
            (2024, 2, 29, ScheduleWeekday::Thu),
            (2026, 12, 25, ScheduleWeekday::Fri),
            (2026, 12, 31, ScheduleWeekday::Thu),
            (2027, 1, 1, ScheduleWeekday::Fri),
            (2028, 2, 29, ScheduleWeekday::Tue),
        ];
        for (y, m, d, expected_wd) in cases {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
            assert_eq!(weekday_from_days(days), expected_wd);
        }
    }

    #[test]
    fn compute_next_run_daily_same_day_and_next_day() {
        // 2026-12-25 08:30+08:00
        let morning = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);
        let daily_0900 = ScheduleSpec::Daily { hour: 9, minute: 0 };
        let next = compute_next_run_at_ms(&daily_0900, morning, None, UTC8).unwrap();
        assert_eq!(next, local_civil_to_epoch_ms(2026, 12, 25, 9, 0, UTC8));

        // 2026-12-25 09:00+08:00 -> must advance to tomorrow 09:00
        let at_0900 = local_civil_to_epoch_ms(2026, 12, 25, 9, 0, UTC8);
        let next_day = compute_next_run_at_ms(&daily_0900, at_0900, None, UTC8).unwrap();
        assert_eq!(next_day, local_civil_to_epoch_ms(2026, 12, 26, 9, 0, UTC8));
    }

    #[test]
    fn compute_next_run_weekly_and_interval_and_once() {
        // 2026-12-25 is Friday; next Mon/Wed at 09:30 is Mon 2026-12-28 09:30
        let fri_noon = local_civil_to_epoch_ms(2026, 12, 25, 12, 0, UTC8);
        let weekly = ScheduleSpec::Weekly {
            weekdays: vec![ScheduleWeekday::Wed, ScheduleWeekday::Mon],
            hour: 9,
            minute: 30,
        };
        let next = compute_next_run_at_ms(&weekly, fri_noon, None, UTC8).unwrap();
        assert_eq!(next, local_civil_to_epoch_ms(2026, 12, 28, 9, 30, UTC8));

        // Interval every 30 min with historical last run advances cleanly past now_ms
        let interval = ScheduleSpec::Interval { every_minutes: 30 };
        let last = fri_noon - 75 * 60_000; // 75 mins ago -> +90 mins from last = +15 mins from now
        let next_int = compute_next_run_at_ms(&interval, fri_noon, Some(last), UTC8).unwrap();
        assert_eq!(next_int, fri_noon + 15 * 60_000);

        // Once in future returns Some; in past returns None
        let once_future = ScheduleSpec::Once {
            run_at_ms: fri_noon + 3_600_000,
        };
        assert_eq!(
            compute_next_run_at_ms(&once_future, fri_noon, None, UTC8),
            Some(fri_noon + 3_600_000)
        );
        let once_past = ScheduleSpec::Once {
            run_at_ms: fri_noon - 1_000,
        };
        assert_eq!(compute_next_run_at_ms(&once_past, fri_noon, None, UTC8), None);
    }

    #[test]
    fn compute_next_run_cron_supports_steps_ranges_and_leap_day() {
        // Weekday 09:00: 2026-12-25 (Fri) 10:00 -> next is Mon 2026-12-28 09:00
        let fri_10 = local_civil_to_epoch_ms(2026, 12, 25, 10, 0, UTC8);
        let spec = ScheduleSpec::Cron {
            expr: "0 9 * * 1-5".into(),
        };
        let next = compute_next_run_at_ms(&spec, fri_10, None, UTC8).unwrap();
        assert_eq!(next, local_civil_to_epoch_ms(2026, 12, 28, 9, 0, UTC8));

        // Leap day cron: Feb 29 08:15 from 2026-12-25 -> 2028-02-29 08:15
        let leap = ScheduleSpec::Cron {
            expr: "15 8 29 2 *".into(),
        };
        let next_leap = compute_next_run_at_ms(&leap, fri_10, None, UTC8).unwrap();
        assert_eq!(next_leap, local_civil_to_epoch_ms(2028, 2, 29, 8, 15, UTC8));

        assert!(ParsedCron::parse("0 9 * *").is_err());
        assert!(ParsedCron::parse("60 9 * * *").is_err());
        assert!(ParsedCron::parse("*/0 * * * *").is_err());
    }

    #[test]
    fn format_next_run_compact_covers_all_buckets() {
        let now = local_civil_to_epoch_ms(2026, 12, 25, 2, 0, UTC8);
        assert_eq!(format_next_run_compact(Some(now + 30_000), true, now, UTC8), "即将运行");
        assert_eq!(format_next_run_compact(Some(now + 15 * 60_000), true, now, UTC8), "15m 后");
        assert_eq!(format_next_run_compact(Some(now + 2 * 3_600_000), true, now, UTC8), "2h 后");
        // Same day > 6h away: 09:00 (7h after 02:00) -> "下次 09:00"
        let same_day_0900 = local_civil_to_epoch_ms(2026, 12, 25, 9, 0, UTC8);
        assert_eq!(
            format_next_run_compact(Some(same_day_0900), true, now, UTC8),
            "下次 09:00"
        );
        // Tomorrow 09:00
        let tomorrow_0900 = local_civil_to_epoch_ms(2026, 12, 26, 9, 0, UTC8);
        assert_eq!(
            format_next_run_compact(Some(tomorrow_0900), true, now, UTC8),
            "明天 09:00"
        );
        // Within 7 days (Mon Dec 28)
        let mon_0900 = local_civil_to_epoch_ms(2026, 12, 28, 9, 0, UTC8);
        assert_eq!(
            format_next_run_compact(Some(mon_0900), true, now, UTC8),
            "周一 09:00"
        );
        // Beyond 7 days
        let jan_05 = local_civil_to_epoch_ms(2027, 1, 5, 14, 30, UTC8);
        assert_eq!(
            format_next_run_compact(Some(jan_05), true, now, UTC8),
            "01-05 14:30"
        );
        // Disabled / finished
        assert_eq!(format_next_run_compact(Some(same_day_0900), false, now, UTC8), "已暂停");
        assert_eq!(format_next_run_compact(None, true, now, UTC8), "已结束");
    }

    #[test]
    fn wo_223_upcoming_runs_validation_summary_and_cli_generation() {
        // 2026-12-25 is Friday 08:30+08:00
        let now = local_civil_to_epoch_ms(2026, 12, 25, 8, 30, UTC8);

        // 1. compute_upcoming_runs_at_ms across Once, Daily, Workdays, Interval, Cron
        let once_future = ScheduleSpec::Once {
            run_at_ms: now + 3_600_000,
        };
        assert_eq!(
            compute_upcoming_runs_at_ms(&once_future, now, None, UTC8, 5),
            vec![now + 3_600_000]
        );
        let once_past = ScheduleSpec::Once {
            run_at_ms: now - 1_000,
        };
        assert!(compute_upcoming_runs_at_ms(&once_past, now, None, UTC8, 3).is_empty());

        let workdays = ScheduleSpec::Weekly {
            weekdays: vec![
                ScheduleWeekday::Mon,
                ScheduleWeekday::Tue,
                ScheduleWeekday::Wed,
                ScheduleWeekday::Thu,
                ScheduleWeekday::Fri,
            ],
            hour: 9,
            minute: 0,
        };
        let upcoming_wd = compute_upcoming_runs_at_ms(&workdays, now, None, UTC8, 3);
        assert_eq!(
            upcoming_wd,
            vec![
                local_civil_to_epoch_ms(2026, 12, 25, 9, 0, UTC8), // Fri
                local_civil_to_epoch_ms(2026, 12, 28, 9, 0, UTC8), // Mon (skips Sat/Sun)
                local_civil_to_epoch_ms(2026, 12, 29, 9, 0, UTC8), // Tue
            ]
        );

        let interval = ScheduleSpec::Interval { every_minutes: 45 };
        assert_eq!(
            compute_upcoming_runs_at_ms(&interval, now, None, UTC8, 3),
            vec![now + 45 * 60_000, now + 90 * 60_000, now + 135 * 60_000]
        );

        // 2. validate_schedule_spec_for_save rejects invalid specs
        assert!(validate_schedule_spec_for_save(&once_past, now, UTC8).is_err());
        assert!(validate_schedule_spec_for_save(&once_future, now, UTC8).is_ok());
        assert!(
            validate_schedule_spec_for_save(&ScheduleSpec::Interval { every_minutes: 0 }, now, UTC8)
                .is_err()
        );
        assert!(
            validate_schedule_spec_for_save(
                &ScheduleSpec::Interval {
                    every_minutes: MAX_INTERVAL_MINUTES + 1,
                },
                now,
                UTC8,
            )
            .is_err()
        );
        assert!(
            validate_schedule_spec_for_save(
                &ScheduleSpec::Weekly {
                    weekdays: vec![],
                    hour: 9,
                    minute: 0,
                },
                now,
                UTC8,
            )
            .is_err()
        );
        assert!(
            validate_schedule_spec_for_save(
                &ScheduleSpec::Cron {
                    expr: "0 9 31 2 *".into(),
                },
                now,
                UTC8,
            )
            .is_err()
        );
        assert!(parse_local_datetime_to_epoch_ms("2027-02-29 09:00", UTC8).is_err());
        assert!(parse_local_datetime_to_epoch_ms("2028-02-29 09:00", UTC8).is_ok());

        // 3. format_schedule_spec_summary recognizes workdays, weekend, daily, and cron OR
        assert_eq!(format_schedule_spec_summary(&workdays, UTC8), "每个工作日 09:00");
        assert_eq!(
            format_schedule_spec_summary(
                &ScheduleSpec::Weekly {
                    weekdays: vec![ScheduleWeekday::Sun, ScheduleWeekday::Sat],
                    hour: 10,
                    minute: 30,
                },
                UTC8,
            ),
            "每个周末 10:30"
        );
        assert_eq!(
            format_schedule_spec_summary(
                &ScheduleSpec::Weekly {
                    weekdays: ScheduleWeekday::ALL.to_vec(),
                    hour: 8,
                    minute: 15,
                },
                UTC8,
            ),
            "每天 08:15"
        );
        let cron_or = format_schedule_spec_summary(
            &ScheduleSpec::Cron {
                expr: "0 9 1 * 1".into(),
            },
            UTC8,
        );
        assert!(cron_or.contains("0 9 1 * 1") && cron_or.contains('或'));

        // 4. Fallback spec parsing & round-trip + serde backwards compatibility
        for spec_str in [
            "codex",
            "codex:gpt-5.3-codex",
            "pi:office/cpa/gpt-6.3-astra:max",
            "agy::high",
        ] {
            let parsed = parse_fallback_target_cli_spec(spec_str).expect("valid fallback spec");
            assert_eq!(parsed.to_cli_spec(), spec_str);
        }
        assert!(parse_fallback_target_cli_spec("unknown:model").is_err());
        assert!(parse_fallback_target_cli_spec("codex:gpt-5.3:turbo").is_err());

        // Legacy JSON missing fallback_models / fallback_triggers must deserialize cleanly.
        let legacy_json = r#"{
            "workspace_id": "ws-1",
            "name": "旧草稿",
            "prompt": "测试",
            "harness": "Codex",
            "spec": {"kind": "daily", "hour": 9, "minute": 0},
            "enabled": true
        }"#;
        let legacy_draft: ScheduledTaskDraft =
            serde_json::from_str(legacy_json).expect("legacy draft serde compat");
        assert!(legacy_draft.fallback_models.is_empty());
        assert_eq!(legacy_draft.fallback_triggers, default_fallback_triggers());

        // 5. Equivalent CLI command generation (PowerShell & Bash, create & update)
        let draft = ScheduledTaskDraft {
            id: None,
            workspace_id: "ws-main".into(),
            name: "晨报 'Daily'".into(),
            prompt: "第一行 $HOME\n第二行 \"检查\" & '汇总'".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
            fallback_models: vec![ScheduledTaskFallbackTarget {
                harness: HarnessKind::Pi,
                model_id: Some("office/cpa/gpt-6.3-astra".into()),
                thinking_level: Some(ThinkingLevel::Max),
            }],
            fallback_triggers: vec![
                ScheduledTaskFallbackTrigger::RateLimit,
                ScheduledTaskFallbackTrigger::QuotaExhausted,
            ],
            spec: workdays,
            enabled: false,
        };
        let ps = format_scheduled_task_cli_command_with_tz(&draft, None, CliShellKind::PowerShell, UTC8);
        assert!(ps.starts_with("p4d-cli schedule create "));
        assert!(ps.contains("--workdays 09:00"));
        assert!(ps.contains("--fallback pi:office/cpa/gpt-6.3-astra:max"));
        assert!(ps.contains("--fallback-on 'rate_limit,quota_exhausted'"));
        assert!(ps.contains("--disabled"));
        assert!(!ps.contains("--enabled"));
        assert!(!ps.contains("--clear-model"));
        assert!(!ps.contains("--clear-thinking"));
        assert!(!ps.contains("--clear-permission"));
        assert!(!ps.contains("--clear-fallbacks"));
        assert!(ps.contains("`$HOME`n"));

        let sh = format_scheduled_task_cli_command_with_tz(&draft, Some("sched-42"), CliShellKind::Bash, UTC8);
        assert!(sh.starts_with("p4d-cli schedule update --task-id sched-42 "));
        assert!(sh.contains("$'第一行 $HOME\\n第二行 \"检查\" & \\'汇总\\''"));
        assert!(sh.contains("--name '晨报 '\\''Daily'\\'''"));
        assert!(sh.contains("--disabled"));

        // 6. R-223 Obs-6: `update` formatter explicitly emits reset & enable flags when cleared/enabled
        let reset_draft = ScheduledTaskDraft {
            id: Some("sched-42".into()),
            workspace_id: "ws-main".into(),
            name: "重置状态".into(),
            prompt: "清理配置并重新启用".into(),
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            fallback_models: Vec::new(),
            fallback_triggers: Vec::new(),
            spec: ScheduleSpec::Daily { hour: 9, minute: 0 },
            enabled: true,
        };
        for shell in [CliShellKind::PowerShell, CliShellKind::Bash] {
            let upd = format_scheduled_task_cli_command_with_tz(
                &reset_draft,
                Some("sched-42"),
                shell,
                UTC8,
            );
            assert!(upd.contains("--clear-model"), "missing --clear-model in {upd}");
            assert!(upd.contains("--clear-thinking"), "missing --clear-thinking in {upd}");
            assert!(
                upd.contains("--clear-permission"),
                "missing --clear-permission in {upd}"
            );
            assert!(
                upd.contains("--clear-fallbacks"),
                "missing --clear-fallbacks in {upd}"
            );
            assert!(upd.contains("--enabled"), "missing --enabled in {upd}");
            assert!(!upd.contains("--disabled"), "unexpected --disabled in {upd}");

            let create_cmd =
                format_scheduled_task_cli_command_with_tz(&reset_draft, None, shell, UTC8);
            assert!(!create_cmd.contains("--clear-model"));
            assert!(!create_cmd.contains("--clear-thinking"));
            assert!(!create_cmd.contains("--clear-permission"));
            assert!(!create_cmd.contains("--clear-fallbacks"));
            assert!(!create_cmd.contains("--enabled"));

            // R-223 round-2: In `update` mode, whenever fallback models or explicit triggers are
            // present, ALWAYS emit `--fallback-on <csv>` (even for default 4) so restoring
            // defaults overwrites any prior subset instead of inheriting it.
            let restore_defaults = ScheduledTaskDraft {
                fallback_models: vec![ScheduledTaskFallbackTarget {
                    harness: HarnessKind::Pi,
                    model_id: Some("office/cpa/gpt-6.3-astra".into()),
                    thinking_level: Some(ThinkingLevel::Max),
                }],
                fallback_triggers: default_fallback_triggers(),
                ..reset_draft.clone()
            };
            let upd_restore = format_scheduled_task_cli_command_with_tz(
                &restore_defaults,
                Some("sched-42"),
                shell,
                UTC8,
            );
            assert!(
                upd_restore.contains("--fallback-on 'rate_limit,quota_exhausted,unavailable,startup_timeout'"),
                "expected explicit --fallback-on with default 4 triggers in update mode: {upd_restore}"
            );
            let create_defaults = format_scheduled_task_cli_command_with_tz(
                &restore_defaults,
                None,
                shell,
                UTC8,
            );
            assert!(
                !create_defaults.contains("--fallback-on"),
                "create mode can omit redundant default --fallback-on: {create_defaults}"
            );
        }
    }
}
