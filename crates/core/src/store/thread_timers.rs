//! SQLite persistence and atomic state machine for Schema v29 `thread_timers` (`WO-192`).
//!
//! Provides asynchronous, non-blocking in-session wake timers that:
//! - NEVER mutate `ThreadRunState` during registration or waiting;
//! - Deduplicate idempotently on `(thread_id, request_id)` when `request_id IS NOT NULL`;
//! - Cancel atomically inside the thread-archive SQLite transaction;
//! - Reconcile deterministically on process restart (future `armed` preserved, overdue <= 15m
//!   promoted to `pending_delivery`, overdue > 15m marked `missed`, interrupted `delivering`
//!   marked `undeliverable` without blind resends).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{StoreError, WorkbenchDb, local_calendar_parts_for_epoch_ms, next_unique_id};
use crate::schedule::{local_civil_to_epoch_ms, local_tz_offset_minutes_at, parse_hh_mm};

/// Maximum overdue window (15 minutes) eligible for catch-up wake delivery after a restart.
pub const MAX_TIMER_OVERDUE_MS: i64 = 15 * 60 * 1000;
/// Maximum consecutive pre-dispatch delivery retries before tripping a timer to `undeliverable`.
pub const MAX_TIMER_DELIVERY_RETRIES: u32 = 3;
/// Maximum UTF-8 byte length permitted for a single timer wake message.
pub const MAX_TIMER_MESSAGE_BYTES: usize = 8 * 1024;
/// Maximum allowed delay for `--after-seconds` / `--at` (30 days in seconds).
pub const MAX_TIMER_DELAY_SECS: i64 = 30 * 24 * 3600;

/// Lifecycle state persisted in `thread_timers.state` (`Schema v29`, `WO-192`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadTimerState {
    Armed,
    PendingDelivery,
    Delivering,
    Delivered,
    Missed,
    Undeliverable,
    Cancelled,
}

impl ThreadTimerState {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Armed => "armed",
            Self::PendingDelivery => "pending_delivery",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::Missed => "missed",
            Self::Undeliverable => "undeliverable",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "armed" => Some(Self::Armed),
            "pending_delivery" => Some(Self::PendingDelivery),
            "delivering" => Some(Self::Delivering),
            "delivered" => Some(Self::Delivered),
            "missed" => Some(Self::Missed),
            "undeliverable" => Some(Self::Undeliverable),
            "cancelled" | "canceled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Delivered | Self::Missed | Self::Undeliverable | Self::Cancelled
        )
    }

    /// Returns `true` for timers shown in the desktop composer's compact active wake badge.
    pub const fn is_active_badge(self) -> bool {
        matches!(self, Self::Armed | Self::PendingDelivery)
    }
}

/// One persisted row from `thread_timers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTimerRecord {
    pub id: String,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub message: String,
    pub next_fire_at_ms: i64,
    pub state: ThreadTimerState,
    pub retry_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Input parameters for registering an idempotent in-session wake timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterThreadTimerRequest {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub message: String,
    pub next_fire_at_ms: i64,
}

/// Idempotent registration outcome returned by [`WorkbenchDb::register_thread_timer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegisterThreadTimerOutcome {
    Created(ThreadTimerRecord),
    Existing(ThreadTimerRecord),
}

impl RegisterThreadTimerOutcome {
    pub fn record(&self) -> &ThreadTimerRecord {
        match self {
            Self::Created(rec) | Self::Existing(rec) => rec,
        }
    }

    pub fn into_record(self) -> ThreadTimerRecord {
        match self {
            Self::Created(rec) | Self::Existing(rec) => rec,
        }
    }

    pub const fn is_existing(&self) -> bool {
        matches!(self, Self::Existing(_))
    }
}

/// Filter parameters for [`WorkbenchDb::list_thread_timers`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ThreadTimerListFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub include_terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Summary emitted by [`WorkbenchDb::reconcile_thread_timers_on_startup`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TimerStartupReconcileReport {
    pub kept_armed: usize,
    pub promoted_pending: Vec<ThreadTimerRecord>,
    pub marked_missed: Vec<ThreadTimerRecord>,
    pub marked_undeliverable: Vec<ThreadTimerRecord>,
    pub cancelled_archived: Vec<ThreadTimerRecord>,
    pub pending_thread_ids: Vec<String>,
    pub affected_thread_ids: Vec<String>,
}

/// Result of recording a definitive pre-dispatch delivery failure for one or more timers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TimerDeliveryFailureReport {
    pub reverted_pending: Vec<ThreadTimerRecord>,
    pub tripped_undeliverable: Vec<ThreadTimerRecord>,
}

/// Exponential backoff delay (ms) for definite pre-dispatch timer delivery failures.
pub const fn timer_delivery_retry_backoff_ms(retry_count: u32) -> i64 {
    match retry_count {
        0 | 1 => 2_000,
        2 => 8_000,
        _ => 30_000,
    }
}

/// Formats `fire_at_ms` in local wall-clock time as `YYYY-MM-DD HH:MM:SS` (or UTC epoch fallback).
pub fn format_timer_fire_timestamp(fire_at_ms: i64) -> String {
    let secs_in_min = fire_at_ms.div_euclid(1000).rem_euclid(60);
    match local_calendar_parts_for_epoch_ms(fire_at_ms) {
        Some((year, month, day, hour, minute)) => {
            format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{secs_in_min:02}")
        }
        None => format!("{fire_at_ms}ms"),
    }
}

/// Parses `--at <RFC3339_OR_LOCAL_TIME>` into a Unix epoch millisecond timestamp.
///
/// Supported formats:
/// - RFC3339 with explicit zone (`2026-12-31T18:30:00+08:00`, `2026-12-31T10:30:00Z`, fractional secs)
/// - Local datetime (`YYYY-MM-DD HH:MM[:SS]`, `YYYY-MM-DD_HH:MM[:SS]`, `YYYY-MM-DDTHH:MM[:SS]`)
/// - Local time-of-day (`HH:MM` or `HH:MM:SS`), resolved to today in `tz_offset_minutes` (or
///   tomorrow when that wall-clock time has already passed relative to `now_ms`).
pub fn parse_wake_at_to_epoch_ms(
    raw: &str,
    now_ms: i64,
    tz_offset_minutes: i32,
) -> Result<i64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("flag '--at' requires a non-empty RFC3339 or local time".into());
    }

    // 1. Strict RFC3339 with explicit timezone (`Z`, `+HH:MM`, `-HH:MM`).
    if let Some(ms) = parse_rfc3339_strict(trimmed) {
        return Ok(ms);
    }

    // 2. Local datetime (`YYYY-MM-DD HH:MM[:SS]`, `YYYY-MM-DD_HH:MM[:SS]`, `YYYY-MM-DDTHH:MM[:SS]`).
    if let Some(ms) = parse_local_datetime_with_optional_secs(trimmed, tz_offset_minutes)? {
        return Ok(ms);
    }

    // 3. Local wall-clock time-of-day (`HH:MM` or `HH:MM:SS`) -> today, or tomorrow if <= now_ms.
    if let Some((hour, minute, second)) = parse_hh_mm_optional_ss(trimmed) {
        let local_secs = now_ms
            .div_euclid(1000)
            .saturating_add(i64::from(tz_offset_minutes) * 60);
        let local_days = local_secs.div_euclid(86_400);
        let (year, month, day) = civil_from_days(local_days);
        let mut candidate_ms = local_civil_to_epoch_ms(
            year,
            month,
            day,
            u32::from(hour),
            u32::from(minute),
            tz_offset_minutes,
        )
        .saturating_add(i64::from(second) * 1000);
        if candidate_ms <= now_ms {
            let (ny, nm, nd) = civil_from_days(local_days + 1);
            candidate_ms = local_civil_to_epoch_ms(
                ny,
                nm,
                nd,
                u32::from(hour),
                u32::from(minute),
                tz_offset_minutes,
            )
            .saturating_add(i64::from(second) * 1000);
        }
        return Ok(candidate_ms);
    }

    Err(format!(
        "invalid --at '{trimmed}' (expected RFC3339 like 2026-12-31T14:30:00+08:00, local datetime YYYY-MM-DD HH:MM[:SS], or HH:MM[:SS])"
    ))
}

/// Convenience wrapper using the host's current local timezone offset at `now_ms`.
pub fn parse_wake_at_local_to_epoch_ms(raw: &str, now_ms: i64) -> Result<i64, String> {
    let tz = local_tz_offset_minutes_at(now_ms);
    parse_wake_at_to_epoch_ms(raw, now_ms, tz)
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn civil_from_days(days_since_unix: i64) -> (i32, u32, u32) {
    let z = days_since_unix + 719_468;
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

fn parse_hh_mm_optional_ss(raw: &str) -> Option<(u8, u8, u8)> {
    let parts: Vec<&str> = raw.split(':').collect();
    match parts.as_slice() {
        [_, _] => {
            let (h, m) = parse_hh_mm(raw).ok()?;
            Some((h, m, 0))
        }
        [hh, mm, ss] if hh.len() == 2 && mm.len() == 2 && ss.len() == 2 => {
            let h = hh.parse::<u8>().ok()?;
            let m = mm.parse::<u8>().ok()?;
            let s = ss.parse::<u8>().ok()?;
            (h <= 23 && m <= 59 && s <= 59).then_some((h, m, s))
        }
        _ => None,
    }
}

fn parse_rfc3339_strict(raw: &str) -> Option<i64> {
    if !raw.is_ascii() || raw.len() < 20 {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = raw[0..4].parse::<i32>().ok()?;
    let month = raw[5..7].parse::<u32>().ok()?;
    let day = raw[8..10].parse::<u32>().ok()?;
    let hour = raw[11..13].parse::<u8>().ok()?;
    let minute = raw[14..16].parse::<u8>().ok()?;
    let second = raw[17..19].parse::<u8>().ok()?;
    if !(1970..=2100).contains(&year)
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let mut rest = &raw[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digit_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digit_len == 0 {
            return None;
        }
        let frac = &after_dot[..digit_len];
        let mut padded = String::with_capacity(3);
        for ch in frac.chars().take(3) {
            padded.push(ch);
        }
        while padded.len() < 3 {
            padded.push('0');
        }
        millis = padded.parse::<i64>().ok()?;
        rest = &after_dot[digit_len..];
    }
    let tz_offset_minutes = if rest.eq_ignore_ascii_case("Z") {
        0_i32
    } else if rest.len() == 6 && matches!(rest.as_bytes()[0], b'+' | b'-') && rest.as_bytes()[3] == b':' {
        let sign = if rest.as_bytes()[0] == b'+' { 1 } else { -1 };
        let tz_h = rest[1..3].parse::<i32>().ok()?;
        let tz_m = rest[4..6].parse::<i32>().ok()?;
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign * (tz_h * 60 + tz_m)
    } else {
        return None;
    };

    let base_ms = local_civil_to_epoch_ms(
        year,
        month,
        day,
        u32::from(hour),
        u32::from(minute),
        tz_offset_minutes,
    );
    Some(base_ms + i64::from(second) * 1000 + millis)
}

fn parse_local_datetime_with_optional_secs(
    raw: &str,
    tz_offset_minutes: i32,
) -> Result<Option<i64>, String> {
    if raw.len() < 16 {
        return Ok(None);
    }
    let Some((date_part, time_part)) = raw
        .split_once(' ')
        .or_else(|| raw.split_once('_'))
        .or_else(|| raw.split_once('T'))
        .or_else(|| raw.split_once('t'))
    else {
        return Ok(None);
    };
    let date_parts: Vec<&str> = date_part.trim().split('-').collect();
    if date_parts.len() != 3 || date_parts[0].len() != 4 {
        return Ok(None);
    }
    let year = date_parts[0]
        .parse::<i32>()
        .map_err(|_| format!("invalid year in --at '{raw}'"))?;
    let month = date_parts[1]
        .parse::<u32>()
        .map_err(|_| format!("invalid month in --at '{raw}'"))?;
    let day = date_parts[2]
        .parse::<u32>()
        .map_err(|_| format!("invalid day in --at '{raw}'"))?;
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) {
        return Err(format!("invalid date in --at '{raw}'"));
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return Err(format!(
            "invalid calendar date {year:04}-{month:02}-{day:02} in --at '{raw}'"
        ));
    }
    let Some((hour, minute, second)) = parse_hh_mm_optional_ss(time_part.trim()) else {
        return Err(format!("invalid time '{}' in --at '{raw}'", time_part.trim()));
    };
    let base_ms = local_civil_to_epoch_ms(
        year,
        month,
        day,
        u32::from(hour),
        u32::from(minute),
        tz_offset_minutes,
    );
    Ok(Some(base_ms + i64::from(second) * 1000))
}

fn normalize_optional(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn row_to_timer_record(row: &Row<'_>) -> rusqlite::Result<ThreadTimerRecord> {
    let state_raw: String = row.get(5)?;
    let state = ThreadTimerState::from_code(&state_raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown thread_timers.state '{state_raw}'"),
            )),
        )
    })?;
    let retry_count_i64: i64 = row.get(6)?;
    Ok(ThreadTimerRecord {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        request_id: row.get(2)?,
        message: row.get(3)?,
        next_fire_at_ms: row.get(4)?,
        state,
        retry_count: u32::try_from(retry_count_i64.max(0)).unwrap_or(u32::MAX),
        retry_after_ms: row.get(7)?,
        last_error: row.get(8)?,
        created_at_ms: row.get(9)?,
        updated_at_ms: row.get(10)?,
    })
}

const SELECT_TIMER_COLUMNS: &str = "
    id, thread_id, request_id, message, next_fire_at_ms, state,
    retry_count, retry_after_ms, last_error, created_at_ms, updated_at_ms
";

fn query_timer_by_id_in_tx(
    tx: &Transaction<'_>,
    timer_id: &str,
) -> rusqlite::Result<Option<ThreadTimerRecord>> {
    tx.query_row(
        &format!("SELECT {SELECT_TIMER_COLUMNS} FROM thread_timers WHERE id = ?1"),
        params![timer_id],
        row_to_timer_record,
    )
    .optional()
}

fn append_timer_journal_in_tx(
    tx: &Transaction<'_>,
    thread_id: Option<&str>,
    event_type: &str,
    payload: serde_json::Value,
    now_ms: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO event_journal (thread_id, event_type, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![thread_id, event_type, payload.to_string(), now_ms],
    )?;
    Ok(())
}

/// Atomically cancels all non-terminal (`armed` / `pending_delivery` / `delivering`) timers
/// owned by `thread_id` inside an existing SQLite transaction (used by `archive_thread_cascade`).
pub(crate) fn cancel_thread_timers_for_thread_in_tx(
    tx: &Transaction<'_>,
    thread_id: &str,
    reason: &str,
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let changed = tx.execute(
        "UPDATE thread_timers
         SET state = 'cancelled',
             last_error = ?1,
             retry_after_ms = NULL,
             updated_at_ms = ?2
         WHERE thread_id = ?3
           AND state IN ('armed', 'pending_delivery', 'delivering')",
        params![reason, now_ms, thread_id],
    )?;
    if changed > 0 {
        append_timer_journal_in_tx(
            tx,
            Some(thread_id),
            "timer.cancelled_on_archive",
            serde_json::json!({
                "thread_id": thread_id,
                "cancelled_count": changed,
                "reason": reason,
            }),
            now_ms,
        )?;
    }
    Ok(changed)
}

impl WorkbenchDb {
    /// Registers an idempotent in-session wake timer for `req.thread_id`.
    ///
    /// Strictly never modifies `threads.status_kind` or `ThreadRunState`.
    /// When `req.request_id` is `Some(...)` and matches an existing `(thread_id, request_id)` row,
    /// returns [`RegisterThreadTimerOutcome::Existing`] without inserting a duplicate.
    pub fn register_thread_timer(
        &mut self,
        req: &RegisterThreadTimerRequest,
        now_ms: i64,
    ) -> Result<RegisterThreadTimerOutcome, StoreError> {
        let thread_id = req.thread_id.trim();
        if thread_id.is_empty() {
            return Err(StoreError::InvalidInput(
                "thread_id must not be empty".into(),
            ));
        }
        let message = req.message.trim();
        if message.is_empty() {
            return Err(StoreError::InvalidInput(
                "timer message must not be empty".into(),
            ));
        }
        if message.len() > MAX_TIMER_MESSAGE_BYTES {
            return Err(StoreError::InvalidInput(format!(
                "timer message exceeds {MAX_TIMER_MESSAGE_BYTES} bytes limit"
            )));
        }
        if req.next_fire_at_ms <= 0 {
            return Err(StoreError::InvalidInput(
                "next_fire_at_ms must be positive".into(),
            ));
        }
        let request_id = normalize_optional(req.request_id.as_deref());

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let archived_opt: Option<Option<i64>> = tx
            .query_row(
                "SELECT archived_at_ms FROM threads WHERE id = ?1",
                params![thread_id],
                |row| row.get(0),
            )
            .optional()?;
        match archived_opt {
            None => {
                return Err(StoreError::NotFound(format!(
                    "thread '{thread_id}' not found"
                )));
            }
            Some(Some(_)) => {
                return Err(StoreError::InvalidInput(format!(
                    "thread '{thread_id}' is archived and cannot schedule wake timers"
                )));
            }
            Some(None) => {}
        }

        if let Some(ref req_id) = request_id
            && let Some(existing) = tx
                .query_row(
                    &format!(
                        "SELECT {SELECT_TIMER_COLUMNS}
                         FROM thread_timers
                         WHERE thread_id = ?1 AND request_id = ?2"
                    ),
                    params![thread_id, req_id],
                    row_to_timer_record,
                )
                .optional()?
        {
            tx.commit()?;
            return Ok(RegisterThreadTimerOutcome::Existing(existing));
        }

        let id = next_unique_id("tmr", now_ms);
        tx.execute(
            "INSERT INTO thread_timers (
                id, thread_id, request_id, message, next_fire_at_ms, state,
                retry_count, retry_after_ms, last_error, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'armed', 0, NULL, NULL, ?6, ?6)",
            params![
                id,
                thread_id,
                request_id.as_deref(),
                message,
                req.next_fire_at_ms,
                now_ms
            ],
        )?;
        let rec = query_timer_by_id_in_tx(&tx, &id)?
            .ok_or_else(|| StoreError::NotFound(id.clone()))?;
        append_timer_journal_in_tx(
            &tx,
            Some(thread_id),
            "timer.registered",
            serde_json::json!({
                "timer_id": rec.id,
                "request_id": rec.request_id,
                "next_fire_at_ms": rec.next_fire_at_ms,
            }),
            now_ms,
        )?;
        tx.commit()?;
        Ok(RegisterThreadTimerOutcome::Created(rec))
    }

    /// Fetches a single `thread_timers` record by ID.
    pub fn get_thread_timer(&self, timer_id: &str) -> Result<Option<ThreadTimerRecord>, StoreError> {
        let trimmed = timer_id.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let rec = self
            .conn
            .query_row(
                &format!("SELECT {SELECT_TIMER_COLUMNS} FROM thread_timers WHERE id = ?1"),
                params![trimmed],
                row_to_timer_record,
            )
            .optional()?;
        Ok(rec)
    }

    /// Queries timers by optional `thread_id` and `include_terminal`, ordered by `next_fire_at_ms ASC`.
    pub fn list_thread_timers(
        &self,
        filter: &ThreadTimerListFilter,
    ) -> Result<Vec<ThreadTimerRecord>, StoreError> {
        let limit = filter.limit.unwrap_or(200).clamp(1, 500) as i64;
        let thread_id = normalize_optional(filter.thread_id.as_deref());
        let mut out = Vec::new();
        match (thread_id.as_deref(), filter.include_terminal) {
            (Some(tid), true) => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {SELECT_TIMER_COLUMNS}
                     FROM thread_timers
                     WHERE thread_id = ?1
                     ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC
                     LIMIT ?2"
                ))?;
                let rows = stmt.query_map(params![tid, limit], row_to_timer_record)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (Some(tid), false) => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {SELECT_TIMER_COLUMNS}
                     FROM thread_timers
                     WHERE thread_id = ?1
                       AND state IN ('armed', 'pending_delivery', 'delivering')
                     ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC
                     LIMIT ?2"
                ))?;
                let rows = stmt.query_map(params![tid, limit], row_to_timer_record)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, true) => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {SELECT_TIMER_COLUMNS}
                     FROM thread_timers
                     ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC
                     LIMIT ?1"
                ))?;
                let rows = stmt.query_map(params![limit], row_to_timer_record)?;
                for row in rows {
                    out.push(row?);
                }
            }
            (None, false) => {
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT {SELECT_TIMER_COLUMNS}
                     FROM thread_timers
                     WHERE state IN ('armed', 'pending_delivery', 'delivering')
                     ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC
                     LIMIT ?1"
                ))?;
                let rows = stmt.query_map(params![limit], row_to_timer_record)?;
                for row in rows {
                    out.push(row?);
                }
            }
        }
        Ok(out)
    }

    /// Lists active badge-visible (`armed` / `pending_delivery`) timers for one thread,
    /// sorted by earliest `next_fire_at_ms ASC`.
    pub fn list_active_thread_timers_for_thread(
        &self,
        thread_id: &str,
    ) -> Result<Vec<ThreadTimerRecord>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SELECT_TIMER_COLUMNS}
             FROM thread_timers
             WHERE thread_id = ?1
               AND state IN ('armed', 'pending_delivery')
             ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![thread_id], row_to_timer_record)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Hydrates all active badge-visible (`armed` / `pending_delivery`) timers grouped by
    /// `thread_id` for `InitialStoreSnapshot`.
    pub fn list_all_active_thread_timers_by_thread(
        &self,
    ) -> Result<BTreeMap<String, Vec<ThreadTimerRecord>>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SELECT_TIMER_COLUMNS}
             FROM thread_timers
             WHERE state IN ('armed', 'pending_delivery')
             ORDER BY thread_id ASC, next_fire_at_ms ASC, created_at_ms ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], row_to_timer_record)?;
        let mut map: BTreeMap<String, Vec<ThreadTimerRecord>> = BTreeMap::new();
        for row in rows {
            let rec = row?;
            map.entry(rec.thread_id.clone()).or_default().push(rec);
        }
        Ok(map)
    }

    /// Cancels a single timer if it is in `armed` or `pending_delivery`.
    ///
    /// - Returns `Ok(None)` when `timer_id` does not exist.
    /// - Returns `Ok(Some(rec))` idempotently when already `cancelled`.
    /// - Returns `Err(StoreError::InvalidInput)` when `expected_thread_id` mismatches or the
    ///   timer is already `delivering` / `delivered` / `missed` / `undeliverable`.
    pub fn cancel_thread_timer(
        &mut self,
        timer_id: &str,
        expected_thread_id: Option<&str>,
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<Option<ThreadTimerRecord>, StoreError> {
        let trimmed = timer_id.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput("timer_id must not be empty".into()));
        }
        let reason_text = normalize_optional(reason).unwrap_or_else(|| "已手动取消定时唤醒".into());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(existing) = query_timer_by_id_in_tx(&tx, trimmed)? else {
            tx.commit()?;
            return Ok(None);
        };
        if let Some(expected_tid) = expected_thread_id.map(str::trim).filter(|s| !s.is_empty())
            && existing.thread_id != expected_tid
        {
            return Err(StoreError::InvalidInput(format!(
                "timer '{}' does not belong to thread '{}'",
                existing.id, expected_tid
            )));
        }
        match existing.state {
            ThreadTimerState::Armed | ThreadTimerState::PendingDelivery => {
                tx.execute(
                    "UPDATE thread_timers
                     SET state = 'cancelled',
                         last_error = ?1,
                         retry_after_ms = NULL,
                         updated_at_ms = ?2
                     WHERE id = ?3 AND state IN ('armed', 'pending_delivery')",
                    params![reason_text, now_ms, trimmed],
                )?;
                let updated = query_timer_by_id_in_tx(&tx, trimmed)?
                    .ok_or_else(|| StoreError::NotFound(trimmed.to_string()))?;
                append_timer_journal_in_tx(
                    &tx,
                    Some(&updated.thread_id),
                    "timer.cancelled",
                    serde_json::json!({
                        "timer_id": updated.id,
                        "reason": reason_text,
                    }),
                    now_ms,
                )?;
                tx.commit()?;
                Ok(Some(updated))
            }
            ThreadTimerState::Cancelled => {
                tx.commit()?;
                Ok(Some(existing))
            }
            other => Err(StoreError::InvalidInput(format!(
                "timer '{}' cannot be cancelled in state '{}'",
                existing.id,
                other.code()
            ))),
        }
    }

    /// Reconciles persisted `thread_timers` on `CoreRuntime` startup (`WO-192`):
    /// - `delivering` (crashed mid-dispatch) -> `undeliverable` (NEVER blindly resend);
    /// - Non-terminal timers belonging to archived threads -> `cancelled`;
    /// - `armed` with `next_fire_at_ms > now_ms` -> stays `armed`;
    /// - `armed` overdue `<= 15 min` -> promoted to `pending_delivery` for catch-up wake;
    /// - `armed` or `pending_delivery` overdue `> 15 min` -> `missed`.
    pub fn reconcile_thread_timers_on_startup(
        &mut self,
        now_ms: i64,
    ) -> Result<TimerStartupReconcileReport, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(ThreadTimerRecord, bool)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT t.id, t.thread_id, t.request_id, t.message, t.next_fire_at_ms, t.state,
                        t.retry_count, t.retry_after_ms, t.last_error, t.created_at_ms, t.updated_at_ms,
                        (th.archived_at_ms IS NOT NULL) AS is_archived
                 FROM thread_timers t
                 INNER JOIN threads th ON th.id = t.thread_id
                 WHERE t.state IN ('armed', 'pending_delivery', 'delivering')
                 ORDER BY t.next_fire_at_ms ASC, t.created_at_ms ASC, t.id ASC"
            ))?;
            let mapped = stmt.query_map([], |row| {
                let rec = row_to_timer_record(row)?;
                let is_archived: i64 = row.get(11)?;
                Ok((rec, is_archived != 0))
            })?;
            let mut list = Vec::new();
            for item in mapped {
                list.push(item?);
            }
            list
        };

        let mut report = TimerStartupReconcileReport::default();
        let mut pending_threads: BTreeSet<String> = BTreeSet::new();
        let mut affected_threads: BTreeSet<String> = BTreeSet::new();

        for (rec, is_archived) in rows {
            if rec.state == ThreadTimerState::Delivering {
                let reason = "核心运行时重启，定时唤醒派发途中受理未知，已标为 undeliverable（未盲目重发）";
                tx.execute(
                    "UPDATE thread_timers
                     SET state = 'undeliverable',
                         last_error = ?1,
                         retry_after_ms = NULL,
                         updated_at_ms = ?2
                     WHERE id = ?3 AND state = 'delivering'",
                    params![reason, now_ms, rec.id],
                )?;
                if let Some(updated) = query_timer_by_id_in_tx(&tx, &rec.id)? {
                    affected_threads.insert(updated.thread_id.clone());
                    report.marked_undeliverable.push(updated);
                }
                continue;
            }

            if is_archived {
                let reason = "所属会话已归档，启动恢复时自动取消定时唤醒";
                tx.execute(
                    "UPDATE thread_timers
                     SET state = 'cancelled',
                         last_error = ?1,
                         retry_after_ms = NULL,
                         updated_at_ms = ?2
                     WHERE id = ?3 AND state IN ('armed', 'pending_delivery')",
                    params![reason, now_ms, rec.id],
                )?;
                if let Some(updated) = query_timer_by_id_in_tx(&tx, &rec.id)? {
                    affected_threads.insert(updated.thread_id.clone());
                    report.cancelled_archived.push(updated);
                }
                continue;
            }

            match rec.state {
                ThreadTimerState::Armed => {
                    if rec.next_fire_at_ms > now_ms {
                        report.kept_armed += 1;
                    } else if now_ms.saturating_sub(rec.next_fire_at_ms) <= MAX_TIMER_OVERDUE_MS {
                        tx.execute(
                            "UPDATE thread_timers
                             SET state = 'pending_delivery',
                                 retry_after_ms = NULL,
                                 updated_at_ms = ?1
                             WHERE id = ?2 AND state = 'armed'",
                            params![now_ms, rec.id],
                        )?;
                        if let Some(updated) = query_timer_by_id_in_tx(&tx, &rec.id)? {
                            pending_threads.insert(updated.thread_id.clone());
                            affected_threads.insert(updated.thread_id.clone());
                            report.promoted_pending.push(updated);
                        }
                    } else {
                        let reason = "重启恢复时已逾期超过 15 分钟，已标为 missed（不再补触发）";
                        tx.execute(
                            "UPDATE thread_timers
                             SET state = 'missed',
                                 last_error = ?1,
                                 retry_after_ms = NULL,
                                 updated_at_ms = ?2
                             WHERE id = ?3 AND state = 'armed'",
                            params![reason, now_ms, rec.id],
                        )?;
                        if let Some(updated) = query_timer_by_id_in_tx(&tx, &rec.id)? {
                            affected_threads.insert(updated.thread_id.clone());
                            report.marked_missed.push(updated);
                        }
                    }
                }
                ThreadTimerState::PendingDelivery => {
                    if now_ms.saturating_sub(rec.next_fire_at_ms) > MAX_TIMER_OVERDUE_MS {
                        let reason = "重启恢复时待投递定时器已逾期超过 15 分钟，已标为 missed";
                        tx.execute(
                            "UPDATE thread_timers
                             SET state = 'missed',
                                 last_error = ?1,
                                 retry_after_ms = NULL,
                                 updated_at_ms = ?2
                             WHERE id = ?3 AND state = 'pending_delivery'",
                            params![reason, now_ms, rec.id],
                        )?;
                        if let Some(updated) = query_timer_by_id_in_tx(&tx, &rec.id)? {
                            affected_threads.insert(updated.thread_id.clone());
                            report.marked_missed.push(updated);
                        }
                    } else {
                        pending_threads.insert(rec.thread_id.clone());
                    }
                }
                _ => {}
            }
        }

        report.pending_thread_ids = pending_threads.into_iter().collect();
        report.affected_thread_ids = affected_threads.into_iter().collect();

        if !report.promoted_pending.is_empty()
            || !report.marked_missed.is_empty()
            || !report.marked_undeliverable.is_empty()
            || !report.cancelled_archived.is_empty()
        {
            append_timer_journal_in_tx(
                &tx,
                None,
                "timer.startup_reconciled",
                serde_json::json!({
                    "kept_armed": report.kept_armed,
                    "promoted_pending": report.promoted_pending.len(),
                    "marked_missed": report.marked_missed.len(),
                    "marked_undeliverable": report.marked_undeliverable.len(),
                    "cancelled_archived": report.cancelled_archived.len(),
                }),
                now_ms,
            )?;
        }
        tx.commit()?;
        Ok(report)
    }

    /// Returns the earliest `next_fire_at_ms` across all `armed` timers (for zero-polling wakeup).
    pub fn earliest_armed_timer_fire_at_ms(&self) -> Result<Option<i64>, StoreError> {
        let val: Option<i64> = self.conn.query_row(
            "SELECT MIN(next_fire_at_ms) FROM thread_timers WHERE state = 'armed'",
            [],
            |row| row.get(0),
        )?;
        Ok(val)
    }

    /// Returns `(thread_id, min_ready_at_ms)` for each thread that currently has `pending_delivery`
    /// timers, where `min_ready_at_ms` is `MIN(COALESCE(retry_after_ms, 0))`.
    pub fn list_pending_delivery_timer_readiness(&self) -> Result<Vec<(String, i64)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, MIN(COALESCE(retry_after_ms, 0))
             FROM thread_timers
             WHERE state = 'pending_delivery'
             GROUP BY thread_id
             ORDER BY MIN(COALESCE(retry_after_ms, 0)) ASC, thread_id ASC",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Atomically transitions all due `armed` timers (`next_fire_at_ms <= now_ms`) to
    /// `pending_delivery`.
    pub fn promote_due_armed_timers(
        &mut self,
        now_ms: i64,
    ) -> Result<Vec<ThreadTimerRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let due_ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM thread_timers
                 WHERE state = 'armed' AND next_fire_at_ms <= ?1
                 ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![now_ms], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        if due_ids.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }
        let mut promoted = Vec::with_capacity(due_ids.len());
        for id in due_ids {
            let rows = tx.execute(
                "UPDATE thread_timers
                 SET state = 'pending_delivery',
                     updated_at_ms = ?1
                 WHERE id = ?2 AND state = 'armed'",
                params![now_ms, id],
            )?;
            if rows > 0
                && let Some(rec) = query_timer_by_id_in_tx(&tx, &id)?
            {
                promoted.push(rec);
            }
        }
        tx.commit()?;
        Ok(promoted)
    }

    /// Lists distinct `thread_id` values having at least one `pending_delivery` timer ready at `now_ms`.
    pub fn list_ready_pending_timer_thread_ids(
        &self,
        now_ms: i64,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT thread_id
             FROM thread_timers
             WHERE state = 'pending_delivery'
               AND (retry_after_ms IS NULL OR retry_after_ms <= ?1)
             ORDER BY thread_id ASC",
        )?;
        let rows = stmt.query_map(params![now_ms], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Atomically claims all ready `pending_delivery` timers for `thread_id` by moving them to
    /// `delivering` so they can be coalesced into a single `SubmitOrigin::TimerWake` prompt.
    pub fn claim_pending_timers_for_thread(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Result<Vec<ThreadTimerRecord>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM thread_timers
                 WHERE thread_id = ?1
                   AND state = 'pending_delivery'
                   AND (retry_after_ms IS NULL OR retry_after_ms <= ?2)
                 ORDER BY next_fire_at_ms ASC, created_at_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![thread_id, now_ms], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        if ids.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }
        let mut claimed = Vec::with_capacity(ids.len());
        for id in ids {
            let rows = tx.execute(
                "UPDATE thread_timers
                 SET state = 'delivering',
                     retry_after_ms = NULL,
                     updated_at_ms = ?1
                 WHERE id = ?2 AND state = 'pending_delivery'",
                params![now_ms, id],
            )?;
            if rows > 0
                && let Some(rec) = query_timer_by_id_in_tx(&tx, &id)?
            {
                claimed.push(rec);
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// Marks claimed `delivering` timers as `delivered` after native Harness acceptance is confirmed.
    pub fn mark_thread_timers_delivered(
        &mut self,
        timer_ids: &[String],
        now_ms: i64,
    ) -> Result<Vec<ThreadTimerRecord>, StoreError> {
        if timer_ids.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut updated = Vec::with_capacity(timer_ids.len());
        for id in timer_ids {
            let rows = tx.execute(
                "UPDATE thread_timers
                 SET state = 'delivered',
                     retry_after_ms = NULL,
                     last_error = NULL,
                     updated_at_ms = ?1
                 WHERE id = ?2 AND state = 'delivering'",
                params![now_ms, id],
            )?;
            if rows > 0
                && let Some(rec) = query_timer_by_id_in_tx(&tx, id)?
            {
                append_timer_journal_in_tx(
                    &tx,
                    Some(&rec.thread_id),
                    "timer.delivered",
                    serde_json::json!({
                        "timer_id": rec.id,
                        "next_fire_at_ms": rec.next_fire_at_ms,
                    }),
                    now_ms,
                )?;
                updated.push(rec);
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Records a definite pre-dispatch failure for `delivering` timers:
    /// - Reverts to `pending_delivery` with exponential backoff (`retry_after_ms`) while
    ///   `retry_count < MAX_TIMER_DELIVERY_RETRIES`;
    /// - Trips permanently to `undeliverable` once `retry_count >= MAX_TIMER_DELIVERY_RETRIES`.
    pub fn record_thread_timer_delivery_failure(
        &mut self,
        timer_ids: &[String],
        reason: Option<&str>,
        now_ms: i64,
    ) -> Result<TimerDeliveryFailureReport, StoreError> {
        if timer_ids.is_empty() {
            return Ok(TimerDeliveryFailureReport::default());
        }
        let reason_text = normalize_optional(reason).unwrap_or_else(|| "定时唤醒派发前失败".into());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut report = TimerDeliveryFailureReport::default();

        for id in timer_ids {
            let Some(existing) = query_timer_by_id_in_tx(&tx, id)? else {
                continue;
            };
            if existing.state != ThreadTimerState::Delivering {
                continue;
            }
            let next_retry_count = existing.retry_count.saturating_add(1);
            if next_retry_count >= MAX_TIMER_DELIVERY_RETRIES {
                let terminal_reason = format!(
                    "定时唤醒连续投递失败 {next_retry_count} 次（已达上限 {MAX_TIMER_DELIVERY_RETRIES}），已停止重试：{reason_text}"
                );
                tx.execute(
                    "UPDATE thread_timers
                     SET state = 'undeliverable',
                         retry_count = ?1,
                         retry_after_ms = NULL,
                         last_error = ?2,
                         updated_at_ms = ?3
                     WHERE id = ?4 AND state = 'delivering'",
                    params![i64::from(next_retry_count), terminal_reason, now_ms, id],
                )?;
                if let Some(rec) = query_timer_by_id_in_tx(&tx, id)? {
                    append_timer_journal_in_tx(
                        &tx,
                        Some(&rec.thread_id),
                        "timer.delivery_circuit_broken",
                        serde_json::json!({
                            "timer_id": rec.id,
                            "retry_count": next_retry_count,
                            "reason": terminal_reason,
                        }),
                        now_ms,
                    )?;
                    report.tripped_undeliverable.push(rec);
                }
            } else {
                let backoff_ms = timer_delivery_retry_backoff_ms(next_retry_count);
                let retry_after_ms = now_ms.saturating_add(backoff_ms);
                tx.execute(
                    "UPDATE thread_timers
                     SET state = 'pending_delivery',
                         retry_count = ?1,
                         retry_after_ms = ?2,
                         last_error = ?3,
                         updated_at_ms = ?4
                     WHERE id = ?5 AND state = 'delivering'",
                    params![
                        i64::from(next_retry_count),
                        retry_after_ms,
                        reason_text,
                        now_ms,
                        id
                    ],
                )?;
                if let Some(rec) = query_timer_by_id_in_tx(&tx, id)? {
                    append_timer_journal_in_tx(
                        &tx,
                        Some(&rec.thread_id),
                        "timer.reverted_pending_delivery",
                        serde_json::json!({
                            "timer_id": rec.id,
                            "retry_count": next_retry_count,
                            "retry_after_ms": retry_after_ms,
                            "reason": reason_text,
                        }),
                        now_ms,
                    )?;
                    report.reverted_pending.push(rec);
                }
            }
        }
        tx.commit()?;
        Ok(report)
    }

    /// Marks `pending_delivery` / `delivering` timers as `undeliverable` when acceptance is
    /// unknown (e.g., disconnect mid-dispatch) or the target thread is unavailable.
    pub fn mark_thread_timers_undeliverable(
        &mut self,
        timer_ids: &[String],
        reason: &str,
        now_ms: i64,
    ) -> Result<Vec<ThreadTimerRecord>, StoreError> {
        if timer_ids.is_empty() {
            return Ok(Vec::new());
        }
        let reason_text = reason.trim();
        let effective_reason = if reason_text.is_empty() {
            "定时唤醒受理状态未知（未自动重发）"
        } else {
            reason_text
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut updated = Vec::with_capacity(timer_ids.len());
        for id in timer_ids {
            let rows = tx.execute(
                "UPDATE thread_timers
                 SET state = 'undeliverable',
                     retry_after_ms = NULL,
                     last_error = ?1,
                     updated_at_ms = ?2
                 WHERE id = ?3 AND state IN ('pending_delivery', 'delivering')",
                params![effective_reason, now_ms, id],
            )?;
            if rows > 0
                && let Some(rec) = query_timer_by_id_in_tx(&tx, id)?
            {
                append_timer_journal_in_tx(
                    &tx,
                    Some(&rec.thread_id),
                    "timer.undeliverable",
                    serde_json::json!({
                        "timer_id": rec.id,
                        "reason": effective_reason,
                    }),
                    now_ms,
                )?;
                updated.push(rec);
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Marks all non-terminal (`armed` / `pending_delivery` / `delivering`) timers belonging to
    /// `thread_id` as `undeliverable` when the thread is unavailable.
    pub fn mark_thread_timers_undeliverable_for_thread(
        &mut self,
        thread_id: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<usize, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE thread_timers
             SET state = 'undeliverable',
                 retry_after_ms = NULL,
                 last_error = ?1,
                 updated_at_ms = ?2
             WHERE thread_id = ?3
               AND state IN ('armed', 'pending_delivery', 'delivering')",
            params![reason, now_ms, thread_id],
        )?;
        tx.commit()?;
        Ok(changed)
    }

    /// Returns `true` when `thread_id` is currently a delegated child thread inside an active
    /// (non-terminal) delegation execution lifecycle.
    pub fn is_thread_in_active_delegation_lifecycle(
        &self,
        thread_id: &str,
    ) -> Result<bool, StoreError> {
        let active_del: bool = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM delegation_requests
                WHERE child_thread_id = ?1
                  AND phase NOT IN ('succeeded', 'failed', 'cancelled')
             )",
            params![thread_id],
            |row| row.get(0),
        )?;
        if active_del {
            return Ok(true);
        }
        let armed_watch: bool = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM delegation_watches
                WHERE target_thread_id = ?1
                  AND state = 'armed'
             )",
            params![thread_id],
            |row| row.get(0),
        )?;
        Ok(armed_watch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{HarnessKind, SubmitOrigin};
    use crate::store::schema::CURRENT_SCHEMA_VERSION;

    #[test]
    fn wo192_schema_v29_migration_crud_idempotency_archive_cascade_and_startup_recovery() {
        assert_eq!(CURRENT_SCHEMA_VERSION, 29);

        let mut db = WorkbenchDb::open_in_memory().expect("open v29 db");
        assert_eq!(db.schema_version(), 29);

        // Verify table + indexes exist.
        let index_names: Vec<String> = {
            let mut stmt = db
                .conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'thread_timers'",
                )
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(index_names.iter().any(|n| n == "ux_thread_timers_thread_request"));
        assert!(index_names.iter().any(|n| n == "idx_thread_timers_state_fire"));
        assert!(index_names.iter().any(|n| n == "idx_thread_timers_thread_state"));

        // Verify `--at` parser (RFC3339, local datetime, HH:MM today vs tomorrow).
        let now_base = parse_wake_at_to_epoch_ms("2026-12-31T10:00:00+08:00", 0, 480).unwrap();
        let at_rfc = parse_wake_at_to_epoch_ms("2026-12-31T14:30:00+08:00", now_base, 480).unwrap();
        assert_eq!(at_rfc - now_base, 4 * 3_600_000 + 30 * 60_000);
        let at_local = parse_wake_at_to_epoch_ms("2026-12-31 14:30", now_base, 480).unwrap();
        assert_eq!(at_local, at_rfc);
        let at_today_hhmm = parse_wake_at_to_epoch_ms("14:30", now_base, 480).unwrap();
        assert_eq!(at_today_hhmm, at_rfc);
        let at_tomorrow_hhmm = parse_wake_at_to_epoch_ms("09:00", now_base, 480).unwrap();
        assert_eq!(at_tomorrow_hhmm - now_base, 23 * 3_600_000);

        let now = 1_760_000_000_000_i64;
        let ws = db.open_or_create_project(r"D:\repo\wo192-store", now).unwrap();
        let (thr_a, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "会话 A",
                HarnessKind::Codex,
                None,
                None,
                &SubmitOrigin::default(),
                now,
            )
            .unwrap();
        let (thr_b, _, _) = db
            .submit_prompt(
                &ws.id,
                None,
                "会话 B",
                HarnessKind::Agy,
                None,
                None,
                &SubmitOrigin::default(),
                now,
            )
            .unwrap();

        // 1. Idempotent registration with `(thread_id, request_id)` + multiple NULL request_ids.
        let r1 = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_a.id.clone(),
                    request_id: Some("req-dup".into()),
                    message: "10 分钟后检查 CI".into(),
                    next_fire_at_ms: now + 600_000,
                },
                now,
            )
            .unwrap();
        assert!(!r1.is_existing());
        let r1_dup = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_a.id.clone(),
                    request_id: Some("req-dup".into()),
                    message: "重复提交不应新建".into(),
                    next_fire_at_ms: now + 900_000,
                },
                now + 1000,
            )
            .unwrap();
        assert!(r1_dup.is_existing());
        assert_eq!(r1.record().id, r1_dup.record().id);
        assert_eq!(r1_dup.record().message, "10 分钟后检查 CI");

        // Same request_id on a different thread is allowed.
        let r_other = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_b.id.clone(),
                    request_id: Some("req-dup".into()),
                    message: "会话 B 独立定时".into(),
                    next_fire_at_ms: now + 300_000,
                },
                now,
            )
            .unwrap();
        assert!(!r_other.is_existing());
        assert_ne!(r_other.record().id, r1.record().id);

        // Cancel single timer.
        let cancelled = db
            .cancel_thread_timer(&r1.record().id, Some(&thr_a.id), Some("不再需要"), now + 2000)
            .unwrap()
            .expect("cancelled timer");
        assert_eq!(cancelled.state, ThreadTimerState::Cancelled);
        assert_eq!(cancelled.last_error.as_deref(), Some("不再需要"));

        // Non-terminal list excludes cancelled; include_terminal includes it.
        let active_a = db
            .list_thread_timers(&ThreadTimerListFilter {
                thread_id: Some(thr_a.id.clone()),
                include_terminal: false,
                limit: None,
            })
            .unwrap();
        assert!(active_a.is_empty());
        let all_a = db
            .list_thread_timers(&ThreadTimerListFilter {
                thread_id: Some(thr_a.id.clone()),
                include_terminal: true,
                limit: None,
            })
            .unwrap();
        assert_eq!(all_a.len(), 1);
        assert_eq!(all_a[0].state, ThreadTimerState::Cancelled);

        // 2. Archive cascade atomically cancels all non-terminal timers for the archived thread.
        let b_armed = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_b.id.clone(),
                    request_id: None,
                    message: "归档前待触发".into(),
                    next_fire_at_ms: now + 120_000,
                },
                now,
            )
            .unwrap()
            .into_record();
        let archived = db.archive_thread_cascade(&thr_b.id, now + 5_000).unwrap();
        assert!(archived.iter().any(|t| t.id == thr_b.id));
        for tid in [&r_other.record().id, &b_armed.id] {
            let rec = db.get_thread_timer(tid).unwrap().unwrap();
            assert_eq!(
                rec.state,
                ThreadTimerState::Cancelled,
                "archive_thread_cascade must cancel timer {tid}"
            );
        }

        // 3. Startup recovery covering all 4 restart cases on thr_a:
        //    (a) future armed -> stays Armed
        //    (b) overdue <= 15m -> promoted to PendingDelivery
        //    (c) overdue > 15m  -> marked Missed
        //    (d) delivering     -> marked Undeliverable (no blind resend)
        let restart_now = now + 3_600_000;
        let t_future = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_a.id.clone(),
                    request_id: Some("rec-future".into()),
                    message: "尚未到期".into(),
                    next_fire_at_ms: restart_now + 600_000,
                },
                now,
            )
            .unwrap()
            .into_record();
        let t_catchup = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_a.id.clone(),
                    request_id: Some("rec-catchup".into()),
                    message: "逾期 5 分钟补触发".into(),
                    next_fire_at_ms: restart_now - 5 * 60_000,
                },
                now,
            )
            .unwrap()
            .into_record();
        let t_missed = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_a.id.clone(),
                    request_id: Some("rec-missed".into()),
                    message: "逾期 20 分钟标 missed".into(),
                    next_fire_at_ms: restart_now - (MAX_TIMER_OVERDUE_MS + 5 * 60_000),
                },
                now,
            )
            .unwrap()
            .into_record();
        let t_delivering = db
            .register_thread_timer(
                &RegisterThreadTimerRequest {
                    thread_id: thr_a.id.clone(),
                    request_id: Some("rec-delivering".into()),
                    message: "崩溃时停在 delivering".into(),
                    next_fire_at_ms: restart_now - 10_000,
                },
                now,
            )
            .unwrap()
            .into_record();
        db.conn
            .execute(
                "UPDATE thread_timers SET state = 'delivering' WHERE id = ?1",
                params![t_delivering.id],
            )
            .unwrap();

        let report = db
            .reconcile_thread_timers_on_startup(restart_now)
            .expect("startup reconcile");
        assert_eq!(report.kept_armed, 1);
        assert_eq!(report.promoted_pending.len(), 1);
        assert_eq!(report.promoted_pending[0].id, t_catchup.id);
        assert_eq!(report.marked_missed.len(), 1);
        assert_eq!(report.marked_missed[0].id, t_missed.id);
        assert_eq!(report.marked_undeliverable.len(), 1);
        assert_eq!(report.marked_undeliverable[0].id, t_delivering.id);

        assert_eq!(
            db.get_thread_timer(&t_future.id).unwrap().unwrap().state,
            ThreadTimerState::Armed
        );
        assert_eq!(
            db.get_thread_timer(&t_catchup.id).unwrap().unwrap().state,
            ThreadTimerState::PendingDelivery
        );
        assert_eq!(
            db.get_thread_timer(&t_missed.id).unwrap().unwrap().state,
            ThreadTimerState::Missed
        );
        assert_eq!(
            db.get_thread_timer(&t_delivering.id)
                .unwrap()
                .unwrap()
                .state,
            ThreadTimerState::Undeliverable
        );
    }
}
