//! Session-bottom compact metrics strip & expandable detail popover (`WO-007`).
//!
//! Displays 5 truthful telemetry dimensions directly below the composer dock:
//! 1. **额度** (agy account quota remaining % & window, with manual refresh + multi-group detail)
//! 2. **上下文** (context window used / limit / percentage)
//! 3. **性能** (TTFT / output tok/s / turn duration)
//! 4. **缓存** (cached read / write tokens & hit rate)
//! 5. **费用估算** (public-price USD estimate with itemized breakdown & unpriced-model notice)
//!
//! Strict honesty invariant: any unmeasured field renders as `—` (strip) or `未知` (detail),
//! never fabricated zeroes. The quota panel uses a 15 DIP floor, including tooltips.

use std::collections::BTreeMap;
use std::time::Duration;

use gpui::{
    Bounds, Context, Corners, FontWeight, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, PathBuilder, Pixels, SharedString, StatefulInteractiveElement,
    Styled, Window, canvas, div, fill, linear_color_stop, linear_gradient, point,
    prelude::FluentBuilder, px, size, svg,
};
use gpui_component::input::{Input, Textarea};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::command::ThreadContextInspectorSnapshot;
use workbench_core::context::{CapabilityProfile, FactKind, FactScopeKind};
use workbench_core::model::{
    AgyQuotaSnapshot, CodexRateLimitWindow, CodexRateLimitsSnapshot, HarnessKind, LongSessionPhase,
    LongSessionPolicyConfig, QuotaBucket, QuotaPeriodKind, SessionUsageSnapshot, TurnMetrics,
    format_compact_tokens, format_cost_micros, format_duration_ms, format_permille_percent,
    format_speed_x10,
};
use workbench_core::store::{
    AgyBillingProvenance, ContextDeliveryStatus, ThreadTimerRecord, ThreadTimerState,
};
use workbench_core::theme::{SignalPriority, ThemeMode};

use crate::composer::ComposerPopupMenu;
use crate::layout::WorkbenchShell;
use crate::theme::motion::{
    QUOTA_CANVAS_HEIGHT, QUOTA_CANVAS_PAD_LEFT, QUOTA_CANVAS_PAD_RIGHT, QUOTA_CANVAS_PAD_TOP,
    QuotaBarOpenDelta, QuotaBarRenderFrame, QuotaParticlePalette, QuotaTransitionKind,
    lerp_rgb_u8, rgb_u8_to_hsla,
};
use crate::theme::{GpuiTheme, QuotaExternalWindow};
use crate::thread::context_proposals::{ArchivedFactEditorGlobal, wo164_ui_font_px};

/// Which session-bottom detail popover is currently open (`WO-010`, `WO-127`, `WO-160`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsagePopoverKind {
    /// `agy` account quota breakdown across model groups.
    Quota,
    /// Context window, performance, cache hit rate, and token/cost breakdown.
    Context,
    /// Per-thread long-session auto-maintenance explanation popover (`WO-127`).
    LongSessionHelp,
    /// Per-thread pinned facts manager + read-only turn context inspector (`WO-160`).
    ContextFacts,
    /// Per-thread active async wake timers compact cancel list (`WO-192`).
    ThreadTimers,
}

/// Active tab inside the `UsagePopoverKind::ContextFacts` popover (`WO-160`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContextFactsPopoverTab {
    #[default]
    PinnedFacts,
    TurnContext,
}

/// Honest tooltip text for a thread's [`ContextDeliveryStatus`] (`WO-160` §4.1).
pub const fn honest_delivery_status_tooltip(status: ContextDeliveryStatus) -> &'static str {
    match status {
        ContextDeliveryStatus::Synced => {
            "宿主已收到该代次有效固定事实的可靠投递回执（不保证模型主观遵守，亦不代表已核实供应商计费倍率）"
        }
        ContextDeliveryStatus::Pending => "存在未送达的固定事实或项目约定变更，将在下一轮同步",
        ContextDeliveryStatus::Unknown => "上次投递后发生断连或超时，受理状态未知，待对账确认",
        ContextDeliveryStatus::ConservativeRepeat => {
            "当前会话无法直接观测压缩步号，将在必要时采用保守重复同步策略"
        }
    }
}

/// Short label for a thread's [`ContextDeliveryStatus`] (`WO-160` §4.1).
pub const fn honest_delivery_status_label(status: ContextDeliveryStatus) -> &'static str {
    match status {
        ContextDeliveryStatus::Synced => "已同步",
        ContextDeliveryStatus::Pending => "待下一轮同步",
        ContextDeliveryStatus::Unknown => "受理未知",
        ContextDeliveryStatus::ConservativeRepeat => "保守同步",
    }
}

/// Per-render per-thread context facts & read-only inspector state synchronized via
/// `cx.set_global` from `WorkbenchShell::render` (`WO-160`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerContextFactsState {
    pub thread_id: Option<String>,
    pub inspector: ThreadContextInspectorSnapshot,
    pub active_tab: ContextFactsPopoverTab,
}

impl ComposerContextFactsState {
    /// Strictly visible for existing local threads only; hidden on remote views & drafts.
    pub fn is_visible(&self, is_remote: bool) -> bool {
        !is_remote
            && self
                .thread_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
    }

    pub fn is_readonly_review_locked(&self, is_remote: bool) -> bool {
        self.is_visible(is_remote)
            && self.inspector.capability_profile == CapabilityProfile::ReadOnlyReview
    }

    pub fn capsule_label(&self) -> String {
        if self.inspector.pending_proposals.is_empty() {
            format!(
                "固定事实 {} · 第 {} 代",
                self.inspector.active_facts.len(),
                self.inspector.compaction_generation.max(0)
            )
        } else {
            format!(
                "固定事实 {} · 待审 {} · 第 {} 代",
                self.inspector.active_facts.len(),
                self.inspector.pending_proposals.len(),
                self.inspector.compaction_generation.max(0)
            )
        }
    }
}

impl gpui::Global for ComposerContextFactsState {}

/// Formats a timer's `next_fire_at_ms` as local `HH:MM` (or fixed UTC offset for deterministic tests).
pub fn format_thread_timer_hh_mm_with_offset(
    fire_at_ms: i64,
    fixed_offset_minutes: Option<i32>,
) -> String {
    let secs = fire_at_ms.div_euclid(1000);
    let display_secs = match fixed_offset_minutes {
        Some(mins) => secs.saturating_add(i64::from(mins) * 60),
        None => secs,
    };
    match reset_calendar_parts(display_secs, fixed_offset_minutes.is_none()) {
        Some((_, _, hour, minute)) => format!("{hour:02}:{minute:02}"),
        None => "待触发".to_string(),
    }
}

/// Formats a timer's `next_fire_at_ms` as compact `MM-DD HH:MM` for the popover list.
pub fn format_thread_timer_detail_time(fire_at_ms: i64) -> String {
    let secs = fire_at_ms.div_euclid(1000);
    match reset_calendar_parts(secs, true) {
        Some((month, day, hour, minute)) => format!("{month:02}-{day:02} {hour:02}:{minute:02}"),
        None => "待触发".to_string(),
    }
}

/// Per-render active in-session wake timers state synchronized via `cx.set_global`
/// from `WorkbenchShell::render` (`WO-192`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerThreadTimersState {
    pub thread_id: Option<String>,
    pub timers: Vec<ThreadTimerRecord>,
}

impl ComposerThreadTimersState {
    /// Active badge timers strictly limited to `Armed` / `PendingDelivery` for the current local thread.
    pub fn active_timers(&self) -> Vec<&ThreadTimerRecord> {
        let mut list: Vec<&ThreadTimerRecord> = self
            .timers
            .iter()
            .filter(|t| t.state.is_active_badge())
            .collect();
        list.sort_by_key(|t| (t.next_fire_at_ms, t.created_at_ms));
        list
    }

    /// Completely hidden (`0px` footprint) on remote views, drafts, or when no active timer exists.
    pub fn is_visible(&self, is_remote: bool) -> bool {
        !is_remote
            && self
                .thread_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
            && !self.active_timers().is_empty()
    }

    /// Compact badge label (e.g. `定时唤醒 1 · 14:30`) using the system local timezone.
    pub fn badge_label(&self) -> Option<String> {
        self.badge_label_with_offset(None)
    }

    /// Deterministic variant of [`Self::badge_label`] accepting an explicit UTC offset in minutes.
    pub fn badge_label_with_offset(&self, fixed_offset_minutes: Option<i32>) -> Option<String> {
        let active = self.active_timers();
        let earliest = active.first()?;
        let hh_mm =
            format_thread_timer_hh_mm_with_offset(earliest.next_fire_at_ms, fixed_offset_minutes);
        Some(format!("定时唤醒 {} · {hh_mm}", active.len()))
    }
}

impl gpui::Global for ComposerThreadTimersState {}

/// Per-render snapshot synchronized via `cx.set_global` from `WorkbenchShell::render` for the
/// session-bottom metrics strip and its detail popovers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerUsageMetricsState {
    pub harness: HarnessKind,
    pub model_id: Option<String>,
    pub is_remote: bool,
    pub turn_metrics: TurnMetrics,
    pub usage: Option<SessionUsageSnapshot>,
    pub agy_quota: Option<AgyQuotaSnapshot>,
    pub agy_quota_refreshing: bool,
    pub agy_quota_error: Option<String>,
}

/// Per-render live Codex account rate-limit snapshot synchronized via `cx.set_global`
/// from `WorkbenchShell::render` (`WO-091`). Stored as a dedicated GPUI global so existing
/// `ComposerUsageMetricsState` struct literals stay source-compatible across panels.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerCodexRateLimitsState {
    pub snapshot: Option<CodexRateLimitsSnapshot>,
}

impl gpui::Global for ComposerCodexRateLimitsState {}

/// Per-render per-thread long-session auto-maintenance snapshot synchronized via `cx.set_global`
/// from `WorkbenchShell::render` (`WO-127`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ComposerLongSessionState {
    /// Active local thread ID (`None` for remote sessions or unsaved new-session drafts).
    pub thread_id: Option<String>,
    /// Whether long-session auto-maintenance is enabled for `thread_id`.
    pub enabled: bool,
    /// Live safe-point maintenance phase for `thread_id`.
    pub phase: LongSessionPhase,
    /// Shared global maintenance parameters (thresholds & relay count) shown in the help popover.
    pub policy: LongSessionPolicyConfig,
}

impl ComposerLongSessionState {
    /// Returns whether the per-thread long-session toggle & `?` help button should be shown
    /// (strictly visible for existing local threads only; hidden for remote sessions & drafts).
    pub fn is_visible(&self, is_remote: bool) -> bool {
        !is_remote
            && self
                .thread_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
    }

    /// Concise status text rendered beside the capsule switch on the bottom usage bar.
    pub fn status_label(&self) -> &'static str {
        if !self.enabled {
            return "未开";
        }
        match self.phase {
            LongSessionPhase::Draining { .. } => "排空中",
            LongSessionPhase::Compacting { .. } => "压缩中",
            LongSessionPhase::Normal | LongSessionPhase::ReadyForSeamlessRelay { .. } => "已开",
        }
    }

    /// True when the active enabled thread is currently draining children or compacting.
    pub fn is_active_maintenance(&self) -> bool {
        self.enabled
            && matches!(
                self.phase,
                LongSessionPhase::Draining { .. } | LongSessionPhase::Compacting { .. }
            )
    }
}

impl gpui::Global for ComposerLongSessionState {}

/// Local usage cost & token aggregate observed inside one quota window (`WO-101`, `WO-152`).
pub use workbench_core::model::QuotaWindowUsageSample;

/// Per-render quota particle animation frames, open-session deltas, external window preference,
/// and cached window back-calculation samples synchronized via `cx.set_global` from
/// `WorkbenchShell::render` (`WO-101`, `WO-191`).
#[derive(Debug, Clone, Default)]
pub struct ComposerQuotaVisualState {
    pub snap_elapsed_secs: Option<f32>,
    pub bar_frames: BTreeMap<String, QuotaBarRenderFrame>,
    pub bar_open_deltas: BTreeMap<String, QuotaBarOpenDelta>,
    pub external_window: QuotaExternalWindow,
    pub backcalc_samples: BTreeMap<String, QuotaWindowUsageSample>,
}

impl gpui::Global for ComposerQuotaVisualState {}

/// Duration (seconds) over which the quota progress bar erodes from 100% down to `remaining_pct`.
pub const QUOTA_SNAP_ERODE_SECS: f32 = 0.95;
/// Total duration (seconds) of the quota "Thanos snap" particle effect before settling completely.
pub const QUOTA_SNAP_TOTAL_SECS: f32 = 1.45;
const QUOTA_SNAP_PARTICLE_COUNT: usize = 32;

/// Color phase along a dissolving ember/ash particle's lifetime (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaSnapParticleStage {
    /// Freshly detached from the burning edge: warm gold / amber.
    Gold,
    /// Mid-flight ember: orange-red glow.
    Ember,
    /// Tail-end smoke / ash: faded grey dust.
    Ash,
}

/// One deterministic ember/ash particle painted on the transparent `gpui::canvas` overlay (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaSnapParticle {
    /// Horizontal coordinate normalized to the progress bar width (`0.0..=1.0`, may drift past 1.0).
    pub x_ratio: f32,
    /// Vertical offset in DIP relative to the progress bar center (negative drifts upward).
    pub y_offset_px: f32,
    /// Square particle side length in DIP (`2.0..=4.0`).
    pub size_px: f32,
    /// Opacity in `[0.0, 1.0]`.
    pub alpha: f32,
    /// Lifecycle progress in `[0.0, 1.0]` used for gold -> ember -> ash color gradient.
    pub life: f32,
    /// Discrete lifecycle color stage.
    pub stage: QuotaSnapParticleStage,
}

/// Deterministic single-frame state of the quota "Thanos snap" erosion animation (`WO-101`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSnapFrame {
    /// Visual remaining percentage (`0.0..=100.0`) rendered for the progress bar at `elapsed_secs`.
    pub displayed_pct: f32,
    /// Active visible ember/ash particles for this frame.
    pub particles: Vec<QuotaSnapParticle>,
    /// `true` once the effect has fully finished (or no erosion is required at 100% remaining).
    pub is_finished: bool,
}

fn snap_hash_u64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn snap_unit_f32(seed: u64, salt: u64) -> f32 {
    let h = snap_hash_u64(seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    ((h >> 40) as f32) / ((1u32 << 24) as f32)
}

fn quota_snap_seed(key: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Computes the deterministic progress-bar erosion width and floating ember/ash particles for
/// a single frame of the first-open quota "Thanos snap" animation (`WO-101`).
///
/// - Over `0.0s..0.95s`, `displayed_pct` eases out from `100.0%` down to `remaining_pct`.
/// - Over `0.0s..1.45s`, 32 deterministic ember/ash particles detach along the burning front and
///   just-eroded wake `[displayed_pct .. 100%]`, drifting up-right with gentle sine flutter and
///   fading cleanly to `alpha = 0` by `1.45s`.
/// - When `remaining_pct >= 100.0` (0% used) or `elapsed_secs >= 1.45`, settles immediately with
///   zero particles and `is_finished = true`.
pub fn compute_quota_snap_state(
    remaining_pct: f32,
    elapsed_secs: f32,
    seed: u64,
) -> QuotaSnapFrame {
    let target = if remaining_pct.is_finite() {
        remaining_pct.clamp(0.0, 100.0)
    } else {
        100.0
    };
    if target >= 99.999 {
        return QuotaSnapFrame {
            displayed_pct: 100.0,
            particles: Vec::new(),
            is_finished: true,
        };
    }
    if !elapsed_secs.is_finite() || elapsed_secs >= QUOTA_SNAP_TOTAL_SECS {
        return QuotaSnapFrame {
            displayed_pct: target,
            particles: Vec::new(),
            is_finished: true,
        };
    }
    let t = elapsed_secs.max(0.0);
    let erode_u = (t / QUOTA_SNAP_ERODE_SECS).clamp(0.0, 1.0);
    let eased = 1.0 - (1.0 - erode_u).powi(3);
    let displayed_pct = 100.0 - (100.0 - target) * eased;

    let tail_env = ((QUOTA_SNAP_TOTAL_SECS - t) / 0.18).clamp(0.0, 1.0);
    let mut particles = Vec::with_capacity(QUOTA_SNAP_PARTICLE_COUNT);
    for i in 0..QUOTA_SNAP_PARTICLE_COUNT {
        let base = (i as u64).wrapping_mul(11).wrapping_add(1);
        let r1 = snap_unit_f32(seed, base);
        let r2 = snap_unit_f32(seed, base + 1);
        let r3 = snap_unit_f32(seed, base + 2);
        let r4 = snap_unit_f32(seed, base + 3);
        let r5 = snap_unit_f32(seed, base + 4);
        let r6 = snap_unit_f32(seed, base + 5);
        let r7 = snap_unit_f32(seed, base + 6);

        let frac = (i as f32 + 0.5) / (QUOTA_SNAP_PARTICLE_COUNT as f32);
        let spawn_t = (frac * 0.85 + r1 * 0.03).clamp(0.01, 0.88);
        let age = t - spawn_t;
        if age < 0.0 {
            continue;
        }
        let max_life = (QUOTA_SNAP_TOTAL_SECS - spawn_t).max(0.14);
        let lifetime = (0.58 + r2 * 0.24).min(max_life);
        if age >= lifetime {
            continue;
        }
        let life = (age / lifetime).clamp(0.0, 1.0);

        let front_u = (spawn_t / QUOTA_SNAP_ERODE_SECS).clamp(0.0, 1.0);
        let front_eased = 1.0 - (1.0 - front_u).powi(3);
        let front_pct = 100.0 - (100.0 - target) * front_eased;
        let wake_span = (100.0 - front_pct).max(0.0);
        let origin_pct = (front_pct + wake_span * (r3 * 0.35)).clamp(target, 100.0);

        let vx_ratio = 0.025 + r4 * 0.075;
        let sway = (life * std::f32::consts::TAU * (1.2 + r5 * 0.8) + r6 * std::f32::consts::TAU)
            .sin()
            * 0.008;
        let x_ratio = origin_pct / 100.0 + vx_ratio * life.powf(0.85) + sway;

        let start_y = (r6 - 0.5) * 3.0;
        let rise_px = 5.0 + r7 * 5.2;
        let flutter_y = (life * std::f32::consts::TAU * 1.4 + r4 * 6.0).sin() * 1.1;
        let y_offset_px = start_y - rise_px * (1.0 - (1.0 - life).powi(2)) + flutter_y;

        let base_size = 2.2 + r5 * 1.8;
        let size_px = (base_size * (1.0 - 0.24 * life)).clamp(2.0, 4.0);

        let fade_in = (life / 0.10).clamp(0.0, 1.0);
        let fade_out = (1.0 - life).powf(1.45);
        let alpha = (fade_in * fade_out * tail_env * 0.95).clamp(0.0, 1.0);
        if alpha <= 0.01 {
            continue;
        }

        let stage = if life < 0.30 {
            QuotaSnapParticleStage::Gold
        } else if life < 0.65 {
            QuotaSnapParticleStage::Ember
        } else {
            QuotaSnapParticleStage::Ash
        };

        particles.push(QuotaSnapParticle {
            x_ratio,
            y_offset_px,
            size_px,
            alpha,
            life,
            stage,
        });
    }

    QuotaSnapFrame {
        displayed_pct,
        particles,
        is_finished: false,
    }
}

fn lerp_rgb_hex(a: u32, b: u32, t: f32) -> u32 {
    let u = t.clamp(0.0, 1.0);
    let ar = ((a >> 16) & 0xff) as f32;
    let ag = ((a >> 8) & 0xff) as f32;
    let ab = (a & 0xff) as f32;
    let br = ((b >> 16) & 0xff) as f32;
    let bg = ((b >> 8) & 0xff) as f32;
    let bb = (b & 0xff) as f32;
    let r = (ar + (br - ar) * u).round().clamp(0.0, 255.0) as u32;
    let g = (ag + (bg - ag) * u).round().clamp(0.0, 255.0) as u32;
    let bl = (ab + (bb - ab) * u).round().clamp(0.0, 255.0) as u32;
    (r << 16) | (g << 8) | bl
}

fn quota_snap_particle_color(
    gold_hex: u32,
    ember_hex: u32,
    ash_hex: u32,
    life: f32,
    alpha: f32,
) -> gpui::Hsla {
    let hex = if life < 0.45 {
        lerp_rgb_hex(gold_hex, ember_hex, life / 0.45)
    } else {
        lerp_rgb_hex(ember_hex, ash_hex, (life - 0.45) / 0.55)
    };
    gpui::Hsla::from(gpui::rgb(hex)).opacity(alpha.clamp(0.0, 1.0))
}

/// Model family filter applied when aggregating local `usage_analytics` spend for one quota card (`WO-101`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuotaModelFamily {
    All,
    Gemini,
    ClaudeAndGpt,
    ClaudeOnly,
    GptOnly,
}

fn is_openai_o_series_model(lower: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| matches!(tok, "o1" | "o3" | "o4"))
}

impl QuotaModelFamily {
    pub fn from_group_name(group_name: Option<&str>) -> Self {
        let Some(raw) = group_name.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::All;
        };
        let lower = raw.to_ascii_lowercase();
        let has_gemini = lower.contains("gemini");
        let has_claude = lower.contains("claude");
        let has_gpt = lower.contains("gpt");
        match (has_gemini, has_claude, has_gpt) {
            (true, false, false) => Self::Gemini,
            (false, true, true) => Self::ClaudeAndGpt,
            (false, true, false) => Self::ClaudeOnly,
            (false, false, true) => Self::GptOnly,
            _ => Self::All,
        }
    }

    pub fn matches_model(self, model: &str) -> bool {
        let lower = model.trim().to_ascii_lowercase();
        match self {
            Self::All => true,
            Self::Gemini => lower.contains("gemini"),
            Self::ClaudeAndGpt => {
                lower.contains("claude")
                    || lower.contains("gpt")
                    || is_openai_o_series_model(&lower)
            }
            Self::ClaudeOnly => lower.contains("claude"),
            Self::GptOnly => lower.contains("gpt") || is_openai_o_series_model(&lower),
        }
    }
}

/// Query descriptor for computing local window spend for a single quota card on a background thread (`WO-101`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaBackcalcWindowSpec {
    pub cache_key: String,
    pub harness: HarnessKind,
    pub model_family: QuotaModelFamily,
    pub start_ms: i64,
    pub end_ms: i64,
    pub reset_at_ms: Option<i64>,
}

const QUOTA_FIVE_HOUR_MS: i64 = 5 * 3_600_000;
const QUOTA_WEEKLY_MS: i64 = 7 * 86_400_000;

#[derive(Debug, Clone, Copy, PartialEq)]
enum QuotaPaceStatus {
    Exhausted,
    Sampling,
    Sustainable { projected_remaining_pct: f32 },
    Depleting { eta_secs: u64 },
}

impl QuotaPaceStatus {
    fn tick_tooltip(self, remaining_time_ratio: f32) -> String {
        let mut tip = format!("时间基线 · 还剩 {:.0}% 时间", remaining_time_ratio * 100.);
        if matches!(self, Self::Sustainable { .. } | Self::Depleting { .. }) {
            tip.push_str("，额度条短于刻度时预计会提前耗尽");
        }
        tip
    }

    fn priority(self, remaining_pct: f32) -> SignalPriority {
        match self {
            Self::Exhausted => SignalPriority::Error,
            Self::Depleting { eta_secs } if eta_secs <= 25 * 60 || remaining_pct <= 12.0 => {
                SignalPriority::Error
            }
            Self::Depleting { .. } => SignalPriority::Pending,
            Self::Sustainable { .. } if remaining_pct <= 20.0 => SignalPriority::Pending,
            _ => SignalPriority::Success,
        }
    }

    fn label(self, leading: bool) -> String {
        match self {
            Self::Exhausted => "已耗尽".into(),
            Self::Sampling => "采样中".into(),
            Self::Sustainable {
                projected_remaining_pct,
            } if leading => {
                format!("充裕 · 重置余 {}%", projected_remaining_pct.round())
            }
            Self::Sustainable { .. } => "充裕".into(),
            Self::Depleting { eta_secs } => format!("~{} 耗尽", format_quota_duration(eta_secs)),
        }
    }
}

fn quota_window_expired(resets_at_ms: Option<i64>, now_ms: i64) -> bool {
    resets_at_ms.is_some_and(|reset| reset <= now_ms)
}

/// WO-148: the marker tracks time left, independently of the animated quota fill.
fn quota_pace(
    remaining_pct: f32,
    window_secs: u64,
    resets_at_ms: Option<i64>,
    now_ms: i64,
) -> (QuotaPaceStatus, Option<f32>) {
    let unknown = (QuotaPaceStatus::Sampling, None);
    if !remaining_pct.is_finite() || quota_window_expired(resets_at_ms, now_ms) {
        return unknown;
    }
    if remaining_pct <= 0.0 {
        return (QuotaPaceStatus::Exhausted, None);
    }
    let Some(window_ms) = window_secs.checked_mul(1000) else {
        return unknown;
    };
    let Some(reset) = resets_at_ms.filter(|_| now_ms >= 0) else {
        return unknown;
    };
    let left_ms = (reset - now_ms) as u64;
    if remaining_pct > 100.0 || left_ms > window_ms {
        return unknown;
    }
    let elapsed_ms = window_ms - left_ms;
    let passed = elapsed_ms as f64 / window_ms as f64;
    let tick = (passed >= 0.03).then_some((1.0 - passed) as f32);
    if passed < 0.05 {
        return (QuotaPaceStatus::Sampling, tick);
    }

    let remaining = f64::from(remaining_pct);
    let used = 100.0 - remaining;
    // Compare both percentages at the input precision. Widening only the reported
    // percentage would misclassify equal fractional values (e.g. 91.7% left).
    let time_left_pct = (100.0 * left_ms as f64 / window_ms as f64) as f32;
    let status = if remaining_pct < time_left_pct {
        let eta_secs = (elapsed_ms as f64 / 1000.0 * remaining / used).round() as u64;
        QuotaPaceStatus::Depleting { eta_secs }
    } else {
        QuotaPaceStatus::Sustainable {
            projected_remaining_pct: if remaining_pct == time_left_pct {
                0.0
            } else {
                (100.0 - used / passed) as f32
            },
        }
    };
    (status, tick)
}

fn format_quota_duration(secs: u64) -> String {
    if secs < 60 {
        return "<1m".into();
    }
    let mins = secs.saturating_add(30) / 60;
    let hours = mins / 60;
    match (hours, mins % 60) {
        (0, _) => format!("{mins}m"),
        (24.., _) if hours.is_multiple_of(24) => format!("{}d", hours / 24),
        (24.., _) => format!("{}d {}h", hours / 24, hours % 24),
        (_, 0) => format!("{hours}h"),
        (_, m) => format!("{hours}h {m}m"),
    }
}

/// Stable cache key for one `agy` quota bucket card.
pub fn agy_quota_backcalc_key(bucket: &QuotaBucket) -> String {
    format!("agy:{}:{}:{}", bucket.group_order, bucket.id, bucket.window)
}

/// Stable cache key for one `Codex` rate-limit window card (`primary` / `secondary`).
pub fn codex_quota_backcalc_key(role: &str) -> String {
    format!("codex:{role}")
}

/// Parses a quota window duration in milliseconds from its typed period or raw label.
pub fn parse_quota_window_duration_ms(period: QuotaPeriodKind, raw_window: &str) -> i64 {
    // Local analytics can query a fallback interval. Forecasts require a known period.
    known_quota_window_ms(period, raw_window).unwrap_or(QUOTA_FIVE_HOUR_MS)
}

fn known_quota_window_ms(period: QuotaPeriodKind, raw_window: &str) -> Option<i64> {
    match period {
        QuotaPeriodKind::FiveHour => Some(QUOTA_FIVE_HOUR_MS),
        QuotaPeriodKind::Weekly => Some(QUOTA_WEEKLY_MS),
        QuotaPeriodKind::Unknown => {
            let trimmed = raw_window.trim().to_ascii_lowercase();
            let multiplier = match trimmed.as_bytes().last()? {
                b'h' => 3_600_000,
                b'd' => 86_400_000,
                b'm' => 60_000,
                _ => return None,
            };
            trimmed[..trimmed.len() - 1]
                .parse::<i64>()
                .ok()
                .filter(|&n| n > 0)?
                .checked_mul(multiplier)
        }
    }
}

/// Resolves half-open `[start_ms, end_ms)` covering `[window_start_ms, now_ms]` for a quota window.
/// Falls back to `[now_ms - window_duration_ms, now_ms]` when `reset_at_ms` is absent or out of range.
pub fn resolve_quota_window_bounds(
    reset_at_ms: Option<i64>,
    window_duration_ms: i64,
    now_ms: i64,
) -> (i64, i64) {
    let duration = window_duration_ms.max(60_000);
    let start_ms = match reset_at_ms {
        Some(reset_ms) => {
            let candidate = reset_ms.saturating_sub(duration);
            if candidate < now_ms && now_ms.saturating_sub(candidate) <= duration.saturating_mul(2)
            {
                candidate
            } else {
                now_ms.saturating_sub(duration)
            }
        }
        None => now_ms.saturating_sub(duration),
    };
    let end_ms = now_ms.max(start_ms).saturating_add(1);
    (start_ms, end_ms)
}

/// Builds background `usage_analytics` query specs for every bucket in an `AgyQuotaSnapshot` (`WO-101`).
pub fn build_agy_quota_backcalc_specs(
    snapshot: &AgyQuotaSnapshot,
    now_ms: i64,
) -> Vec<QuotaBackcalcWindowSpec> {
    snapshot
        .buckets
        .iter()
        .map(|bucket| {
            let duration_ms = parse_quota_window_duration_ms(bucket.period, &bucket.window);
            let reset_at_ms = agy_reset_ms(bucket);
            let (start_ms, end_ms) = resolve_quota_window_bounds(reset_at_ms, duration_ms, now_ms);
            QuotaBackcalcWindowSpec {
                cache_key: agy_quota_backcalc_key(bucket),
                harness: HarnessKind::Agy,
                model_family: QuotaModelFamily::from_group_name(bucket.group_name.as_deref()),
                start_ms,
                end_ms,
                reset_at_ms,
            }
        })
        .collect()
}

/// Builds background `usage_analytics` query specs for every active window in a `CodexRateLimitsSnapshot` (`WO-101`).
pub fn build_codex_quota_backcalc_specs(
    snapshot: &CodexRateLimitsSnapshot,
    now_ms: i64,
) -> Vec<QuotaBackcalcWindowSpec> {
    let mut specs = Vec::with_capacity(2);
    for (role, window, fallback_ms) in [
        ("primary", snapshot.primary.as_ref(), QUOTA_FIVE_HOUR_MS),
        ("secondary", snapshot.secondary.as_ref(), QUOTA_WEEKLY_MS),
    ] {
        let Some(win) = window else {
            continue;
        };
        let duration_ms = win
            .window_duration_mins
            .filter(|&m| m > 0)
            .map(|m| (m as i64).saturating_mul(60_000))
            .unwrap_or(fallback_ms);
        let reset_at_ms = win.resets_at.and_then(normalize_unix_epoch_ms);
        let (start_ms, end_ms) = resolve_quota_window_bounds(reset_at_ms, duration_ms, now_ms);
        specs.push(QuotaBackcalcWindowSpec {
            cache_key: codex_quota_backcalc_key(role),
            harness: HarnessKind::Codex,
            model_family: QuotaModelFamily::All,
            start_ms,
            end_ms,
            reset_at_ms,
        });
    }
    specs
}

/// Pure back-calculated dollar estimate for a quota window (`WO-101`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBackcalcEstimate {
    pub window_cost_usd: f64,
    pub window_tokens: u64,
    pub used_pct: f64,
    pub remaining_pct: f64,
    pub estimated_total_usd: f64,
    pub estimated_remaining_usd: f64,
    pub short_label: String,
    pub tooltip_text: String,
}

fn format_backcalc_usd(usd: f64) -> String {
    let clamped = usd.max(0.0);
    if clamped < 0.005 {
        "$0".to_string()
    } else if clamped >= 100.0 {
        format!("${clamped:.0}")
    } else if clamped >= 1.0 {
        format!("${clamped:.1}")
    } else {
        format!("${clamped:.2}")
    }
}

/// Estimates remaining & total dollar value for one quota window from local spend and reported
/// percentage utilization (`WO-101`).
///
/// Returns `None` when `used_pct < 1.0`, `window_cost_usd < 0.01`, or any input is non-finite,
/// signaling the UI to display the honest fallback `反推待采样`.
pub fn estimate_quota_backcalc(
    used_pct: f64,
    remaining_pct: f64,
    window_cost_usd: f64,
    window_tokens: u64,
) -> Option<QuotaBackcalcEstimate> {
    if !used_pct.is_finite()
        || !remaining_pct.is_finite()
        || !window_cost_usd.is_finite()
        || used_pct < 1.0
        || window_cost_usd < 0.01
    {
        return None;
    }
    let used_clamped = used_pct.clamp(1.0, 100.0);
    let rem_clamped = remaining_pct.clamp(0.0, 100.0);
    let estimated_total_usd = window_cost_usd / (used_clamped / 100.0);
    let estimated_remaining_usd = (estimated_total_usd * (rem_clamped / 100.0)).max(0.0);

    let rem_str = format_backcalc_usd(estimated_remaining_usd);
    let total_str = format_backcalc_usd(estimated_total_usd);
    let short_label = format!("约剩 {rem_str} / 总 {total_str}");

    let used_display = used_clamped.round() as u32;
    let tokens_part = if window_tokens > 0 {
        format!("（{} tok）", format_compact_tokens(window_tokens))
    } else {
        String::new()
    };
    let tooltip_text = format!(
        "本窗口本地已耗 ${window_cost_usd:.2}{tokens_part}，按已用 {used_display}% 反推窗口总额约 {total_str}（仅供参考）"
    );

    Some(QuotaBackcalcEstimate {
        window_cost_usd,
        window_tokens,
        used_pct: used_clamped,
        remaining_pct: rem_clamped,
        estimated_total_usd,
        estimated_remaining_usd,
        short_label,
        tooltip_text,
    })
}

impl ComposerUsageMetricsState {
    fn context_metrics(&self) -> (Option<u64>, Option<u64>, Option<u16>) {
        let usage = self.usage.as_ref();
        let ctx_used = usage
            .and_then(|u| u.context_used_tokens)
            .or(self.turn_metrics.context_used_tokens);
        let ctx_window = usage
            .and_then(|u| u.context_window_tokens)
            .or(self.turn_metrics.context_window_tokens)
            .filter(|&w| w > 0);
        let ctx_permille = usage
            .and_then(|u| u.context_usage_permille)
            .or_else(|| match (ctx_used, ctx_window) {
                (Some(u), Some(w)) => SessionUsageSnapshot::ratio_permille(u, w),
                _ => None,
            });
        (ctx_used, ctx_window, ctx_permille)
    }

    /// Returns whether the active session supports `agy` account quota display & popover.
    pub fn supports_agy_quota(&self) -> bool {
        self.harness == HarnessKind::Agy && !self.is_remote
    }

    /// Returns whether the active session is a local `Codex` session eligible for Codex rate limits.
    pub fn supports_codex_quota(&self) -> bool {
        self.harness == HarnessKind::Codex && !self.is_remote
    }

    /// Returns whether the active local `Codex` session currently holds a non-empty rate-limit snapshot.
    pub fn has_codex_quota_data(&self, codex_rate_limits: Option<&CodexRateLimitsSnapshot>) -> bool {
        self.supports_codex_quota() && codex_rate_limits.is_some_and(|snap| !snap.is_empty())
    }

    /// Returns whether the quota trigger & popover should be interactive for the active harness.
    /// - `Agy` (local): always supported (manual refresh + cached buckets)
    /// - `Codex` (local): supported once a live `CodexRateLimitsSnapshot` is received
    /// - `Pi` / remote: hidden
    pub fn supports_quota_popover(
        &self,
        codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
    ) -> bool {
        self.supports_agy_quota() || self.has_codex_quota_data(codex_rate_limits)
    }
}

impl gpui::Global for ComposerUsageMetricsState {}

/// Visual tone for one compact metric segment on the bottom strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageMetricTone {
    Faint,
    Muted,
    Caution,
    Danger,
}

/// One labeled item on the compact session-bottom status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageStripItem {
    pub id: &'static str,
    pub text: String,
    pub tone: UsageMetricTone,
}

/// Pure, GPUI-free projection of the Scheme A integrated dock footer meters (`WO-104`):
/// 3 core meters (`额度` for local agy/Codex, `上下文`, `费用`). Secondary performance & cache
/// metrics remain accessible in hover tooltips and the expandable `UsagePopoverKind::Context`
/// detail popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageStripSummary {
    pub quota_item: Option<UsageStripItem>,
    pub quota_remaining_permille: Option<u16>,
    pub quota_tooltip_text: Option<String>,
    pub context_items: Vec<UsageStripItem>,
    pub context_usage_permille: Option<u16>,
    pub context_tooltip_text: String,
    pub items: Vec<UsageStripItem>,
    pub compact_text: String,
    pub tooltip_text: String,
}

/// Vertical height (DIP) reserved by the Scheme A integrated dock footer metrics bar
/// (`WO-104`), incorporated into `ComposerGeometry` (`WO-086` / `R-007 P1-7`).
pub const COMPOSER_USAGE_BAR_HEIGHT: f32 = 40.0;

/// Resolves the currently visible usage popover kind, auto-suppressing `Quota` on sessions
/// that do not support `agy` account quota (`WO-010`).
pub fn resolve_active_usage_popover(
    open_menu: Option<ComposerPopupMenu>,
    supports_agy_quota: bool,
) -> Option<UsagePopoverKind> {
    resolve_active_usage_popover_with_long_session(open_menu, supports_agy_quota, true)
}

/// Resolves the currently visible usage popover kind, additionally suppressing
/// `LongSessionHelp` when the active composer target is not an existing local thread (`WO-127`).
#[allow(dead_code)]
pub fn resolve_active_usage_popover_with_long_session(
    open_menu: Option<ComposerPopupMenu>,
    supports_quota: bool,
    supports_long_session: bool,
) -> Option<UsagePopoverKind> {
    resolve_active_usage_popover_with_timers(
        open_menu,
        supports_quota,
        supports_long_session,
        false,
    )
}

/// Resolves the currently visible usage popover kind, additionally gating `ThreadTimers` on
/// whether the active local thread currently has at least one pending wake timer (`WO-192`).
pub fn resolve_active_usage_popover_with_timers(
    open_menu: Option<ComposerPopupMenu>,
    supports_quota: bool,
    supports_long_session: bool,
    has_active_timers: bool,
) -> Option<UsagePopoverKind> {
    match open_menu {
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota)) if supports_quota => {
            Some(UsagePopoverKind::Quota)
        }
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context)) => {
            Some(UsagePopoverKind::Context)
        }
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::LongSessionHelp))
            if supports_long_session =>
        {
            Some(UsagePopoverKind::LongSessionHelp)
        }
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::ContextFacts))
            if supports_long_session =>
        {
            Some(UsagePopoverKind::ContextFacts)
        }
        Some(ComposerPopupMenu::Usage(UsagePopoverKind::ThreadTimers)) if has_active_timers => {
            Some(UsagePopoverKind::ThreadTimers)
        }
        _ => None,
    }
}

/// Pure state transition for clicking either the quota or context trigger segment on the
/// session-bottom strip:
/// - clicking the trigger of the already-open popover closes it;
/// - clicking the other trigger switches atomically (mutual exclusion);
/// - requesting `Quota` on a non-`agy` or remote session always resolves to closed (`None`).
pub fn next_menu_after_usage_trigger(
    current: Option<ComposerPopupMenu>,
    target: UsagePopoverKind,
    supports_agy_quota: bool,
) -> Option<ComposerPopupMenu> {
    next_menu_after_usage_trigger_with_long_session(current, target, supports_agy_quota, true)
}

/// Pure state transition for clicking any session-bottom usage popover trigger (`Quota`,
/// `Context`, or `LongSessionHelp`), enforcing local-thread gating on `LongSessionHelp` (`WO-127`).
#[allow(dead_code)]
pub fn next_menu_after_usage_trigger_with_long_session(
    current: Option<ComposerPopupMenu>,
    target: UsagePopoverKind,
    supports_quota: bool,
    supports_long_session: bool,
) -> Option<ComposerPopupMenu> {
    next_menu_after_usage_trigger_with_timers(
        current,
        target,
        supports_quota,
        supports_long_session,
        false,
    )
}

/// Pure state transition for clicking any session-bottom usage popover trigger including
/// `ThreadTimers` (`WO-192`).
pub fn next_menu_after_usage_trigger_with_timers(
    current: Option<ComposerPopupMenu>,
    target: UsagePopoverKind,
    supports_quota: bool,
    supports_long_session: bool,
    has_active_timers: bool,
) -> Option<ComposerPopupMenu> {
    if target == UsagePopoverKind::Quota && !supports_quota {
        return None;
    }
    if (target == UsagePopoverKind::LongSessionHelp || target == UsagePopoverKind::ContextFacts)
        && !supports_long_session
    {
        return None;
    }
    if target == UsagePopoverKind::ThreadTimers && !has_active_timers {
        return None;
    }
    let desired = ComposerPopupMenu::Usage(target);
    if current == Some(desired) {
        None
    } else {
        Some(desired)
    }
}

/// Pure state transition for an outside mouse-down (`on_mouse_down_out`) on a usage popover:
/// closes any open usage popover without disturbing unrelated composer menus.
pub fn next_menu_after_usage_popover_mouse_down_out(
    current: Option<ComposerPopupMenu>,
) -> Option<ComposerPopupMenu> {
    match current {
        Some(ComposerPopupMenu::Usage(_)) => None,
        other => other,
    }
}

/// Header title displayed at the top of each independent usage popover.
pub const fn usage_popover_title(kind: UsagePopoverKind) -> &'static str {
    usage_popover_title_for_harness(kind, HarnessKind::Agy)
}

/// Harness-aware header title displayed at the top of each independent usage popover (`WO-091`).
pub const fn usage_popover_title_for_harness(
    kind: UsagePopoverKind,
    harness: HarnessKind,
) -> &'static str {
    match (kind, harness) {
        (UsagePopoverKind::Quota, HarnessKind::Agy) => "账户额度（agy）",
        (UsagePopoverKind::Quota, HarnessKind::Codex) => "账户额度（Codex）",
        (UsagePopoverKind::Quota, HarnessKind::Pi) => "账户额度（Pi）",
        (UsagePopoverKind::Quota, HarnessKind::OpenCode) => "账户额度（OpenCode）",
        (UsagePopoverKind::Quota, HarnessKind::QwenCode) => "账户额度（Qwen Code）",
        (UsagePopoverKind::Quota, HarnessKind::Kilo) => "账户额度（Kilo）",
        (UsagePopoverKind::Quota, HarnessKind::Omp) => "账户额度（OMP）",
        (UsagePopoverKind::Quota, HarnessKind::Cline) => "账户额度（Cline）",
        (UsagePopoverKind::Context, _) => "上下文与会话明细",
        (UsagePopoverKind::LongSessionHelp, _) => "超长会话优化（仅当前会话）",
        (UsagePopoverKind::ContextFacts, _) => "固定事实与本轮上下文",
        (UsagePopoverKind::ThreadTimers, _) => "定时唤醒队列",
    }
}

/// Computes bounded `(width, max_height)` for a specific usage detail popover without ever
/// overflowing narrow or short viewports (`R-007 P1-7` / `WO-010`).
pub fn compute_usage_popover_bounds(
    kind: UsagePopoverKind,
    host_width: f32,
    max_height: f32,
) -> (f32, f32) {
    let max_width = match kind {
        UsagePopoverKind::Quota => 480.0,
        UsagePopoverKind::Context => 440.0,
        UsagePopoverKind::LongSessionHelp => 440.0,
        UsagePopoverKind::ContextFacts => 460.0,
        UsagePopoverKind::ThreadTimers => 380.0,
    };
    let w = host_width.min(max_width).max(0.0);
    let h = max_height.max(0.0);
    (w, h)
}

/// Show the reset in the system zone at the target instant, with the remaining UTC duration.
pub fn format_reset_time_display(raw_iso: Option<&str>) -> String {
    format_reset_time_at(raw_iso, workbench_core::store::unix_epoch_ms() / 1000, None)
}

fn parse_reset_utc_secs(raw: &str) -> Option<i64> {
    parse_reset_utc_ms(raw).map(|ms| ms.div_euclid(1000))
}

fn parse_reset_utc_ms(raw: &str) -> Option<i64> {
    // The shared session parser also accepts zone-less timestamps and normalizes invalid dates.
    // Require an explicit ISO zone and a valid calendar date for quota deadlines.
    if !raw.is_ascii() {
        return None;
    }
    let (head, mut zone) = raw.split_at_checked(19)?;
    if head.as_bytes()[10] != b'T'
        || head.bytes().filter(u8::is_ascii_digit).count() != 14
        || &head[17..] == "60"
    {
        return None;
    }
    if let Some(fraction) = zone.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        zone = &fraction[digits..];
    }
    if zone != "Z" {
        let offset = zone.strip_prefix(['+', '-'])?;
        if offset.len() != 5
            || offset.as_bytes()[2] != b':'
            || offset.bytes().filter(u8::is_ascii_digit).count() != 4
            || &offset[..2] > "23"
            || &offset[3..] > "59"
        {
            return None;
        }
    }
    let ms = workbench_core::harness::local_sessions::parse_timestamp_to_ms(raw)?;
    let max_day = match &head[5..7] {
        "02" => {
            let year = head[..4].parse::<u32>().ok()?;
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            if leap { 29 } else { 28 }
        }
        "04" | "06" | "09" | "11" => 30,
        _ => 31,
    };
    (head[8..10].parse::<u32>().ok()? <= max_day).then_some(ms)
}

fn format_reset_countdown(remaining_secs: i64) -> String {
    if remaining_secs < 60 {
        return "即将重置".to_string();
    }
    if remaining_secs >= 86_400 {
        let days = remaining_secs / 86_400;
        let hours = remaining_secs % 86_400 / 3600;
        return if hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d{hours}h")
        };
    }
    let hours = remaining_secs / 3600;
    let mins = remaining_secs % 3600 / 60;
    if hours == 0 {
        format!("{mins}m")
    } else if mins == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h{mins}m")
    }
}

fn normalize_unix_epoch_ms(raw: i64) -> Option<i64> {
    if raw <= 0 {
        return None;
    }
    if raw >= 100_000_000_000 {
        Some(raw)
    } else {
        raw.checked_mul(1000)
    }
}

fn format_reset_epoch_secs_at(
    reset_secs: i64,
    now_utc_secs: i64,
    fixed_offset_secs: Option<i32>,
) -> Option<String> {
    let display_secs = reset_secs + i64::from(fixed_offset_secs.unwrap_or_default());
    let (month, day, hour, minute) =
        reset_calendar_parts(display_secs, fixed_offset_secs.is_none())?;
    let countdown = format_reset_countdown(reset_secs.saturating_sub(now_utc_secs));
    Some(format!("{month:02}-{day:02} {hour:02}:{minute:02} · {countdown}"))
}

/// A fixed offset uses UTC calendar fields after shifting only the displayed instant.
fn format_reset_time_at(
    raw_iso: Option<&str>,
    now_utc_secs: i64,
    fixed_offset_secs: Option<i32>,
) -> String {
    let Some(raw) = raw_iso.map(str::trim).filter(|s| !s.is_empty()) else {
        return "未知".to_string();
    };
    let Some(reset_secs) = parse_reset_utc_secs(raw) else {
        return raw.to_string();
    };
    format_reset_epoch_secs_at(reset_secs, now_utc_secs, fixed_offset_secs)
        .unwrap_or_else(|| raw.to_string())
}

/// Formats a Codex `resetsAt` Unix epoch timestamp in the system local timezone with the shared
/// WO-084 countdown (`6d5h` / `<1m 即将重置`).
pub fn format_codex_reset_time_display(resets_at: Option<i64>) -> String {
    format_codex_reset_time_at(resets_at, workbench_core::store::unix_epoch_ms() / 1000, None)
}

fn format_codex_reset_time_at(
    resets_at: Option<i64>,
    now_utc_secs: i64,
    fixed_offset_secs: Option<i32>,
) -> String {
    let Some(reset_ms) = resets_at.and_then(normalize_unix_epoch_ms) else {
        return "未知".to_string();
    };
    format_reset_epoch_secs_at(reset_ms / 1000, now_utc_secs, fixed_offset_secs)
        .unwrap_or_else(|| "未知".to_string())
}

/// Computes remaining percentage (`0..=100`) for one Codex rate-limit window.
pub fn codex_window_remaining_percent(window: &CodexRateLimitWindow) -> Option<u8> {
    window
        .used_percent
        .map(|used| 100u8.saturating_sub(used.min(100)))
}

fn codex_reached_at(snap: &CodexRateLimitsSnapshot, now_ms: i64) -> Option<&str> {
    let reason = snap.rate_limit_reached_type.as_deref()?.trim();
    if reason.is_empty() {
        return None;
    }
    // A cached limit reason can outlive its window. Keep it if another window
    // is still exhausted, or if no exhausted window has a known past reset.
    let mut expired = false;
    for win in snap.primary.iter().chain(&snap.secondary) {
        if codex_window_remaining_percent(win) == Some(0) {
            if !quota_window_expired(win.resets_at.and_then(normalize_unix_epoch_ms), now_ms) {
                return Some(reason);
            }
            expired = true;
        }
    }
    (!expired).then_some(reason)
}

/// Compact window duration tag shown in the bottom strip (e.g. `5h`, `周`, `24h`, `30m`).
pub fn codex_window_short_label(mins: Option<u64>, fallback: &'static str) -> String {
    match mins {
        Some(10_080) => "周".to_string(),
        Some(m) if m > 10_080 && m.is_multiple_of(10_080) => format!("{}周", m / 10_080),
        Some(m) if m >= 1_440 && m.is_multiple_of(1_440) => format!("{}d", m / 1_440),
        Some(m) if m >= 60 && m.is_multiple_of(60) => format!("{}h", m / 60),
        Some(m) if m > 0 => format!("{m}m"),
        _ => fallback.to_string(),
    }
}

/// Human-readable window duration heading shown in the Codex quota popover (e.g. `5 小时窗口`, `周窗口`).
pub fn codex_window_display_label(mins: Option<u64>, fallback: &'static str) -> String {
    match mins {
        Some(10_080) => "周窗口".to_string(),
        Some(m) if m > 10_080 && m.is_multiple_of(10_080) => format!("{} 周窗口", m / 10_080),
        Some(m) if m >= 1_440 && m.is_multiple_of(1_440) => format!("{} 天窗口", m / 1_440),
        Some(m) if m >= 60 && m.is_multiple_of(60) => format!("{} 小时窗口", m / 60),
        Some(m) if m > 0 => format!("{m} 分钟窗口"),
        _ => fallback.to_string(),
    }
}

#[cfg(windows)]
fn reset_calendar_parts(secs: i64, local: bool) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(file: *const FILETIME, utc: *mut SYSTEMTIME) -> i32;
        fn SystemTimeToTzSpecificLocalTime(
            zone: *const std::ffi::c_void,
            utc: *const SYSTEMTIME,
            local: *mut SYSTEMTIME,
        ) -> i32;
    }

    // FILETIME counts 100 ns intervals since 1601-01-01.
    let ticks = u64::try_from(secs + 11_644_473_600)
        .ok()?
        .checked_mul(10_000_000)?;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc_st = SYSTEMTIME::default();
    let mut local_st = SYSTEMTIME::default();
    // SAFETY: Both calls receive distinct, live input/output structs. Null selects the system zone.
    unsafe {
        if FileTimeToSystemTime(&file, &mut utc_st) == 0 {
            return None;
        }
        if local && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc_st, &mut local_st) == 0 {
            return None;
        }
    }
    let st = if local { local_st } else { utc_st };
    Some((
        st.wMonth.into(),
        st.wDay.into(),
        st.wHour.into(),
        st.wMinute.into(),
    ))
}

#[cfg(unix)]
fn reset_calendar_parts(secs: i64, local: bool) -> Option<(i32, i32, i32, i32)> {
    let time: libc::time_t = secs.try_into().ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: Both functions initialize our private buffer on success. Check before reading it.
    let tm = unsafe {
        let result = if local {
            libc::localtime_r(&time, tm.as_mut_ptr())
        } else {
            libc::gmtime_r(&time, tm.as_mut_ptr())
        };
        if result.is_null() {
            return None;
        }
        tm.assume_init()
    };
    Some((tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min))
}

#[cfg(not(any(windows, unix)))]
fn reset_calendar_parts(_secs: i64, _local: bool) -> Option<(i32, i32, i32, i32)> {
    None
}

fn quota_tone(used_percent: u8) -> UsageMetricTone {
    if used_percent >= 90 {
        UsageMetricTone::Danger
    } else if used_percent >= 70 {
        UsageMetricTone::Caution
    } else {
        UsageMetricTone::Muted
    }
}

fn context_tone(permille: Option<u16>) -> UsageMetricTone {
    match permille {
        Some(p) if p >= 900 => UsageMetricTone::Danger,
        Some(p) if p >= 700 => UsageMetricTone::Caution,
        _ => UsageMetricTone::Muted,
    }
}

/// Resolved external status-bar projection for an `Agy` quota snapshot (`WO-191`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyExternalBucketSelection<'a> {
    pub bucket: &'a QuotaBucket,
    pub matched_preferred: bool,
    pub window_tag: String,
}

/// Selects the `Agy` quota bucket matching `preferred` (`5h` vs `7d`), preferring the active
/// model's family group and gracefully falling back with an explicit tag when absent (`WO-191`).
pub fn select_agy_external_bucket<'a>(
    snap: &'a AgyQuotaSnapshot,
    model_id: Option<&str>,
    preferred: QuotaExternalWindow,
) -> Option<AgyExternalBucketSelection<'a>> {
    let ordered = snap.ordered_buckets_for_model(model_id);
    let leading = *ordered.first()?;
    let target_period = match preferred {
        QuotaExternalWindow::FiveHour => QuotaPeriodKind::FiveHour,
        QuotaExternalWindow::SevenDay => QuotaPeriodKind::Weekly,
    };

    // 1. Prefer matching period inside the active model's family group (highest usage first).
    let same_group_match = ordered
        .iter()
        .copied()
        .filter(|b| b.group_order == leading.group_order && b.period == target_period)
        .max_by_key(|b| b.used_percent);
    // 2. Otherwise accept a matching period from another group (e.g. shared weekly quota bucket).
    let any_group_match = same_group_match.or_else(|| {
        ordered
            .iter()
            .copied()
            .filter(|b| b.period == target_period)
            .max_by_key(|b| b.used_percent)
    });

    if let Some(bucket) = any_group_match {
        return Some(AgyExternalBucketSelection {
            bucket,
            matched_preferred: true,
            window_tag: preferred.short_label().to_string(),
        });
    }

    let actual_short = match leading.period {
        QuotaPeriodKind::FiveHour => "5h",
        QuotaPeriodKind::Weekly => "7d",
        QuotaPeriodKind::Unknown => leading.period.short_label(),
    };
    Some(AgyExternalBucketSelection {
        bucket: leading,
        matched_preferred: false,
        window_tag: format!("{actual_short}·无{}", preferred.short_label()),
    })
}

/// Resolved external status-bar projection for a `Codex` rate-limit snapshot (`WO-191`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexExternalWindowSelection<'a> {
    pub role: &'static str,
    pub window: &'a CodexRateLimitWindow,
    pub matched_preferred: bool,
    pub window_tag: String,
}

fn codex_window_is_seven_day(role: &str, w: &CodexRateLimitWindow) -> bool {
    w.window_duration_mins.is_some_and(|m| m >= 7 * 1_440)
        || (w.window_duration_mins.is_none() && role == "secondary")
}

fn codex_window_is_five_hour(role: &str, w: &CodexRateLimitWindow) -> bool {
    w.window_duration_mins
        .is_some_and(|m| m > 0 && m <= 24 * 60)
        || (w.window_duration_mins.is_none() && role == "primary")
}

/// Selects the `Codex` rate-limit window matching `preferred` (`5h` vs `7d`), gracefully falling
/// back with an explicit tag when only one window is reported (`WO-191`).
pub fn select_codex_external_window<'a>(
    snap: &'a CodexRateLimitsSnapshot,
    preferred: QuotaExternalWindow,
) -> Option<CodexExternalWindowSelection<'a>> {
    let candidates: Vec<(&'static str, &'static str, &'a CodexRateLimitWindow)> = [
        ("primary", "主窗口", snap.primary.as_ref()),
        ("secondary", "副窗口", snap.secondary.as_ref()),
    ]
    .into_iter()
    .filter_map(|(role, fallback, win)| {
        win.filter(|w| w.used_percent.is_some())
            .map(|w| (role, fallback, w))
    })
    .collect();
    if candidates.is_empty() {
        return None;
    }

    let matched = match preferred {
        QuotaExternalWindow::FiveHour => candidates
            .iter()
            .copied()
            .find(|(role, _, w)| codex_window_is_five_hour(role, w)),
        QuotaExternalWindow::SevenDay => candidates
            .iter()
            .copied()
            .find(|(role, _, w)| codex_window_is_seven_day(role, w)),
    };

    if let Some((role, fallback, window)) = matched {
        let window_tag = match preferred {
            QuotaExternalWindow::SevenDay => "7d".to_string(),
            QuotaExternalWindow::FiveHour => match window.window_duration_mins {
                Some(300) | None => "5h".to_string(),
                other => codex_window_short_label(other, fallback),
            },
        };
        return Some(CodexExternalWindowSelection {
            role,
            window,
            matched_preferred: true,
            window_tag,
        });
    }

    let (role, fallback, window) = candidates[0];
    let actual_short = if window.window_duration_mins == Some(10_080) {
        "7d".to_string()
    } else {
        codex_window_short_label(window.window_duration_mins, fallback)
    };
    Some(CodexExternalWindowSelection {
        role,
        window,
        matched_preferred: false,
        window_tag: format!("{actual_short}·无{}", preferred.short_label()),
    })
}

/// Builds the truthful compact summary items for the session-bottom status bar, separated into
/// the independent harness quota segment (`agy` / `Codex` local; `Pi` & remote hidden) and the
/// context/performance/cache/cost segment.
pub fn build_usage_strip_summary(state: &ComposerUsageMetricsState) -> UsageStripSummary {
    build_usage_strip_summary_with_codex_limits(state, None)
}

/// Builds the truthful compact summary items for the Scheme A integrated dock footer (`WO-104`)
/// with optional live Codex rate limits (`WO-091`), defaulting external display to `5h`.
#[allow(dead_code)]
pub fn build_usage_strip_summary_with_codex_limits(
    state: &ComposerUsageMetricsState,
    codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
) -> UsageStripSummary {
    build_usage_strip_summary_for_window(
        state,
        codex_rate_limits,
        QuotaExternalWindow::FiveHour,
    )
}

/// Builds the truthful compact summary items for the Scheme A integrated dock footer projected to
/// the user's persisted [`QuotaExternalWindow`] (`5h` vs `7d`, `WO-191`).
pub fn build_usage_strip_summary_for_window(
    state: &ComposerUsageMetricsState,
    codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
    external_window: QuotaExternalWindow,
) -> UsageStripSummary {
    build_usage_strip_summary_at_for_window(
        state,
        codex_rate_limits,
        external_window,
        workbench_core::store::unix_epoch_ms(),
    )
}

fn build_usage_strip_summary_at_for_window(
    state: &ComposerUsageMetricsState,
    codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
    external_window: QuotaExternalWindow,
    now_ms: i64,
) -> UsageStripSummary {
    let usage = state.usage.as_ref();

    // 1. Quota (dynamically switched by active local Harness & external 5h/7d preference)
    let mut quota_fallback_note: Option<String> = None;
    let (quota_item, quota_remaining_permille) = if state.supports_agy_quota() {
        let (quota_text, tone, rem_pm) = if let Some(ref snap) = state.agy_quota
            && let Some(sel) =
                select_agy_external_bucket(snap, state.model_id.as_deref(), external_window)
        {
            let bucket = sel.bucket;
            let short = sel.window_tag;
            if !sel.matched_preferred {
                quota_fallback_note = Some(format!(
                    "已选外显 {}，当前引擎暂无 {} 数据，已优雅回退",
                    external_window.short_label(),
                    external_window.short_label()
                ));
            }
            if quota_window_expired(agy_reset_ms(bucket), now_ms) {
                ("额度 待更新".into(), UsageMetricTone::Faint, None)
            } else if QuotaBalance::agy(bucket) == QuotaBalance::BelowPrecision {
                (
                    format!("额度 <0.1% ({short})"),
                    UsageMetricTone::Danger,
                    None,
                )
            } else {
                (
                    format!("额度 {}% ({short})", bucket.remaining_percent),
                    quota_tone(bucket.used_percent),
                    Some(bucket.remaining_permille.min(1000)),
                )
            }
        } else if state.agy_quota_refreshing {
            ("额度 查询中…".to_string(), UsageMetricTone::Muted, None)
        } else if state.agy_quota_error.is_some() {
            ("额度 获取失败".to_string(), UsageMetricTone::Caution, None)
        } else {
            ("额度 —".to_string(), UsageMetricTone::Muted, None)
        };
        (
            Some(UsageStripItem {
                id: "usage-strip-quota",
                text: quota_text,
                tone,
            }),
            rem_pm,
        )
    } else if state.has_codex_quota_data(codex_rate_limits)
        && let Some(snap) = codex_rate_limits
    {
        let selected = select_codex_external_window(snap, external_window);
        let reached = codex_reached_at(snap, now_ms).is_some();
        let (quota_text, tone, rem_pm) = if let Some(sel) = selected
            && let Some(used) = sel.window.used_percent
        {
            if !sel.matched_preferred {
                quota_fallback_note = Some(format!(
                    "已选外显 {}，当前引擎暂无 {} 数据，已优雅回退",
                    external_window.short_label(),
                    external_window.short_label()
                ));
            }
            if quota_window_expired(
                sel.window.resets_at.and_then(normalize_unix_epoch_ms),
                now_ms,
            ) {
                ("额度 待更新".into(), UsageMetricTone::Faint, None)
            } else {
                let remaining = 100u8.saturating_sub(used);
                let short = sel.window_tag;
                let tone = if reached {
                    UsageMetricTone::Danger
                } else {
                    quota_tone(used)
                };
                (
                    format!("额度 {remaining}% ({short})"),
                    tone,
                    Some(u16::from(remaining) * 10),
                )
            }
        } else if reached {
            (
                "额度 已达上限".to_string(),
                UsageMetricTone::Danger,
                Some(0),
            )
        } else {
            ("额度 —".to_string(), UsageMetricTone::Muted, None)
        };
        (
            Some(UsageStripItem {
                id: "usage-strip-quota",
                text: quota_text,
                tone,
            }),
            rem_pm,
        )
    } else {
        (None, None)
    };

    // 2. Context window (core meter #2)
    let (ctx_used, ctx_window, ctx_permille) = state.context_metrics();
    let ctx_text = match (ctx_used, ctx_window, ctx_permille) {
        (Some(used), Some(win), Some(pm)) => format!(
            "上下文 {} ({}/{})",
            format_permille_percent(pm),
            format_compact_tokens(used),
            format_compact_tokens(win)
        ),
        (Some(used), None, _) => format!("上下文 {}", format_compact_tokens(used)),
        _ => "上下文 —".to_string(),
    };
    let ctx_item = UsageStripItem {
        id: "usage-strip-context",
        text: ctx_text,
        tone: context_tone(ctx_permille),
    };

    // Secondary metrics kept for hover tooltip & detail popover (omitted from the slimmed footer)
    let ttft = usage.and_then(SessionUsageSnapshot::effective_ttft_ms);
    let speed = usage.and_then(SessionUsageSnapshot::effective_speed_x10);
    let duration_ms = usage
        .and_then(|u| u.turn_duration_ms)
        .or_else(|| state.turn_metrics.elapsed_secs.map(|s| s.saturating_mul(1000)));
    let mut perf_parts = Vec::new();
    if let Some(ms) = ttft {
        perf_parts.push(format!("首字 {}", format_duration_ms(ms)));
    }
    if let Some(sp) = speed {
        perf_parts.push(format_speed_x10(sp));
    }
    if let Some(ms) = duration_ms {
        perf_parts.push(format_duration_ms(ms));
    }
    let perf_text = if perf_parts.is_empty() {
        "性能 —".to_string()
    } else {
        perf_parts.join(" · ")
    };

    let cache_text = match usage.and_then(SessionUsageSnapshot::effective_cache_hit_permille) {
        Some(pm) => format!("缓存 {}", format_permille_percent(pm)),
        None => "缓存 —".to_string(),
    };

    // 3. Estimated token cost (core meter #3)
    let cost_text = match usage.and_then(|u| u.estimated_cost_micros) {
        Some(micros) => {
            let has_unpriced = usage.is_some_and(|u| !u.unpriced_models.is_empty());
            format!("费用 {}", format_cost_micros(micros, has_unpriced))
        }
        None => "费用 —".to_string(),
    };
    let cost_item = UsageStripItem {
        id: "usage-strip-cost",
        text: cost_text,
        tone: UsageMetricTone::Muted,
    };

    let context_items = vec![ctx_item.clone(), cost_item.clone()];

    let mut items = Vec::with_capacity(context_items.len() + usize::from(quota_item.is_some()));
    if let Some(ref quota) = quota_item {
        items.push(quota.clone());
    }
    items.extend(context_items.iter().cloned());

    let quota_tooltip_text = quota_item.as_ref().map(|item| {
        if let Some(ref note) = quota_fallback_note {
            format!("{}（{note} · 点击展开账户额度）", item.text)
        } else {
            format!("{}（点击展开账户额度）", item.text)
        }
    });
    let context_tooltip_text = format!(
        "{} · {} · {} · {}（点击展开上下文与会话明细）",
        ctx_item.text, perf_text, cache_text, cost_item.text
    );
    let compact_text = items
        .iter()
        .map(|i| i.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ");
    let tooltip_text = format!("{compact_text}（点击展开额度与明细）");

    UsageStripSummary {
        quota_item,
        quota_remaining_permille,
        quota_tooltip_text,
        context_items,
        context_usage_permille: ctx_permille,
        context_tooltip_text,
        items,
        compact_text,
        tooltip_text,
    }
}

fn bar_fill_color(theme: &GpuiTheme, tone: UsageMetricTone) -> gpui::Hsla {
    match tone {
        UsageMetricTone::Faint => theme.line_strong,
        UsageMetricTone::Muted => theme.brand,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Danger => theme.signal_error,
    }
}

fn mini_meter_bar(theme: &GpuiTheme, ratio: f32, fill_color: gpui::Hsla) -> impl IntoElement {
    let clamped = ratio.clamp(0.02, 1.0);
    div()
        .w(px(40.))
        .h(px(5.))
        .flex_shrink_0()
        .rounded(px(3.))
        .bg(theme.active)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(clamped))
                .rounded(px(3.))
                .bg(fill_color),
        )
}

fn mini_long_session_switch(
    theme: &GpuiTheme,
    enabled: bool,
    active_maintenance: bool,
) -> impl IntoElement {
    let (track_bg, track_border, knob_color) = if !enabled {
        (theme.active, theme.line_strong, theme.text_faint)
    } else if active_maintenance {
        (
            theme.signal_pending.opacity(0.16),
            theme.signal_pending.opacity(0.68),
            theme.signal_pending,
        )
    } else {
        (
            theme.signal_success.opacity(0.16),
            theme.signal_success.opacity(0.70),
            theme.signal_success,
        )
    };
    div()
        .w(px(28.))
        .h(px(16.))
        .px(px(2.))
        .flex_shrink_0()
        .rounded_full()
        .bg(track_bg)
        .border_1()
        .border_color(track_border)
        .flex()
        .items_center()
        .when(enabled, |el| el.justify_end())
        .when(!enabled, |el| el.justify_start())
        .child(div().size(px(10.)).rounded_full().bg(knob_color))
}

/// Renders the Scheme A integrated dock footer telemetry strip (`WO-104`) with 3 core meters
/// (`额度` for local agy/Codex, `上下文`, `费用`) and the right-side per-thread long-session
/// auto-maintenance toggle + `?` help trigger (`WO-127`).
///
/// Trigger clicks are handled in `capture_any_mouse_down` (left button only) with
/// `cx.stop_propagation()`, and this footer is mounted inside the Unified Dock BEFORE the usage
/// popover sibling in `render_composer_card`, preserving capture-phase ordering and full `WO-101`
/// first-open quota snap & back-calculation behavior.
pub fn render_usage_metrics_bar(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    open_popover: Option<UsagePopoverKind>,
    host_width: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let codex_rate_limits = cx
        .try_global::<ComposerCodexRateLimitsState>()
        .and_then(|st| st.snapshot.clone());
    let long_session = cx
        .try_global::<ComposerLongSessionState>()
        .cloned()
        .unwrap_or_default();
    let ctx_facts = cx
        .try_global::<ComposerContextFactsState>()
        .cloned()
        .unwrap_or_default();
    let thread_timers = cx
        .try_global::<ComposerThreadTimersState>()
        .cloned()
        .unwrap_or_default();
    let external_window = crate::theme::quota_external_window_preference(cx);
    let summary = build_usage_strip_summary_for_window(
        state,
        codex_rate_limits.as_ref(),
        external_window,
    );
    let quota_open = open_popover == Some(UsagePopoverKind::Quota);
    let context_open = open_popover == Some(UsagePopoverKind::Context);
    let long_session_help_open = open_popover == Some(UsagePopoverKind::LongSessionHelp);
    let context_facts_open = open_popover == Some(UsagePopoverKind::ContextFacts);
    let thread_timers_open = open_popover == Some(UsagePopoverKind::ThreadTimers);
    let show_long_session_controls = long_session.is_visible(state.is_remote);
    let show_context_facts_capsule = ctx_facts.is_visible(state.is_remote);
    let show_thread_timers_badge = thread_timers.is_visible(state.is_remote);
    let show_mini_bars = host_width >= if show_long_session_controls { 600.0 } else { 520.0 };
    let show_cost_meter = host_width >= if show_long_session_controls { 430.0 } else { 360.0 };
    let show_chevron = host_width >= 420.0;
    let quota_item = summary.quota_item;
    let quota_remaining_permille = summary.quota_remaining_permille;
    let quota_tooltip = summary.quota_tooltip_text;
    let context_usage_permille = summary.context_usage_permille;
    let context_tooltip = summary.context_tooltip_text;

    let mut ctx_iter = summary.context_items.into_iter();
    let ctx_item = ctx_iter.next().unwrap_or(UsageStripItem {
        id: "usage-strip-context",
        text: "上下文 —".to_string(),
        tone: UsageMetricTone::Muted,
    });
    let cost_item = ctx_iter.next().unwrap_or(UsageStripItem {
        id: "usage-strip-cost",
        text: "费用 —".to_string(),
        tone: UsageMetricTone::Muted,
    });
    let ctx_value_text = ctx_item
        .text
        .strip_prefix("上下文 ")
        .unwrap_or(&ctx_item.text)
        .to_string();
    let cost_value_text = cost_item
        .text
        .strip_prefix("费用 ")
        .unwrap_or(&cost_item.text)
        .to_string();
    let cost_tooltip = format!("{}（点击展开 Token 与费用明细）", cost_item.text);

    let quota_bar_color = |tone: UsageMetricTone| match tone {
        UsageMetricTone::Danger => theme.signal_error,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Muted => theme.signal_success,
        UsageMetricTone::Faint => theme.line_strong,
    };
    let ctx_bar_color = |tone: UsageMetricTone| match tone {
        UsageMetricTone::Danger => theme.signal_error,
        UsageMetricTone::Caution => theme.signal_pending,
        UsageMetricTone::Muted => theme.signal_running,
        UsageMetricTone::Faint => theme.line_strong,
    };
    let meter_value_color = |tone: UsageMetricTone| match tone {
        UsageMetricTone::Caution => theme.signal_pending_ink,
        UsageMetricTone::Danger => theme.signal_error_ink,
        UsageMetricTone::Faint => theme.text_faint,
        UsageMetricTone::Muted => theme.text,
    };

    div()
        .id("composer-usage-metrics-bar")
        .w_full()
        .h(px(COMPOSER_USAGE_BAR_HEIGHT))
        .flex_shrink_0()
        .px(px(8.))
        .border_t_1()
        .border_color(theme.line)
        .bg(theme.inset.opacity(0.65))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .items_center()
                .gap(px(2.))
                .overflow_hidden()
                .when_some(quota_item, |row, item| {
                    let tip = quota_tooltip
                        .clone()
                        .unwrap_or_else(|| format!("{}（点击展开账户额度）", item.text));
                    let value_text = item
                        .text
                        .strip_prefix("额度 ")
                        .unwrap_or(&item.text)
                        .to_string();
                    let bar_ratio = quota_remaining_permille
                        .filter(|_| show_mini_bars)
                        .map(|pm| f32::from(pm) / 1000.0);
                    let bar_col = quota_bar_color(item.tone);
                    let val_col = meter_value_color(item.tone);
                    row.child(
                        quota_hint(theme, "btn-composer-usage-quota-toggle", tip)
                            .h(px(30.))
                            .text_size(px(15.))
                            .flex_shrink_0()
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .when(quota_open, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_usage_popover(UsagePopoverKind::Quota, cx);
                                        this.on_quota_popover_toggled(cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(theme.text_muted)
                                    .whitespace_nowrap()
                                    .child("额度"),
                            )
                            .when_some(bar_ratio, |el, ratio| {
                                el.child(mini_meter_bar(theme, ratio, bar_col))
                            })
                            .child(
                                div()
                                    .id(SharedString::from(item.id))
                                    .flex_shrink_0()
                                    .font_features(theme.tabular_nums())
                                    .text_color(val_col)
                                    .whitespace_nowrap()
                                    .child(value_text),
                            )
                            .when(show_chevron, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(if quota_open {
                                            theme.text_muted
                                        } else {
                                            theme.text_faint
                                        })
                                        .child(if quota_open { "▴" } else { "▾" }),
                                )
                            }),
                    )
                })
                .child({
                    let bar_ratio = context_usage_permille
                        .filter(|_| show_mini_bars)
                        .map(|pm| f32::from(pm) / 1000.0);
                    let bar_col = ctx_bar_color(ctx_item.tone);
                    let val_col = meter_value_color(ctx_item.tone);
                    div()
                        .id("btn-composer-usage-context-toggle")
                        .h(px(30.))
                        .min_w(px(0.))
                        .px(px(8.))
                        .rounded(theme.r_control)
                        .when(context_open, |el| el.bg(theme.active))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .overflow_hidden()
                        .tooltip(move |window, cx| {
                            Tooltip::new(context_tooltip.clone()).build(window, cx)
                        })
                        .capture_any_mouse_down(cx.listener(
                            |this, event: &MouseDownEvent, window, cx| {
                                if event.button == MouseButton::Left && !window.has_active_prompt()
                                {
                                    this.toggle_usage_popover(UsagePopoverKind::Context, cx);
                                    cx.stop_propagation();
                                }
                            },
                        ))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(theme.fonts.meta())
                                .text_color(theme.text_muted)
                                .whitespace_nowrap()
                                .child("上下文"),
                        )
                        .when_some(bar_ratio, |el, ratio| {
                            el.child(mini_meter_bar(theme, ratio, bar_col))
                        })
                        .child(
                            div()
                                .id(SharedString::from(ctx_item.id))
                                .min_w(px(0.))
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .text_color(val_col)
                                .truncate()
                                .child(ctx_value_text),
                        )
                        .when(show_chevron, |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.fonts.meta())
                                    .text_color(if context_open {
                                        theme.text_muted
                                    } else {
                                        theme.text_faint
                                    })
                                    .child(if context_open { "▴" } else { "▾" }),
                            )
                        })
                })
                .when(show_cost_meter, |row| {
                    let val_col = meter_value_color(cost_item.tone);
                    row.child(
                        div()
                            .id("btn-composer-usage-cost-toggle")
                            .h(px(30.))
                            .flex_shrink_0()
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .when(context_open, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .tooltip(move |window, cx| {
                                Tooltip::new(cost_tooltip.clone()).build(window, cx)
                            })
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_usage_popover(UsagePopoverKind::Context, cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(theme.fonts.meta())
                                    .text_color(theme.text_muted)
                                    .whitespace_nowrap()
                                    .child("费用"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(cost_item.id))
                                    .flex_shrink_0()
                                    .font_features(theme.tabular_nums())
                                    .text_size(theme.fonts.meta())
                                    .text_color(val_col)
                                    .whitespace_nowrap()
                                    .child(cost_value_text),
                            ),
                    )
                }),
        )
        .when(show_thread_timers_badge, |bar| {
            let label = thread_timers
                .badge_label()
                .unwrap_or_else(|| "定时唤醒".to_string());
            let tip = format!(
                "{label} · 点击查看并管理待触发的异步定时唤醒（等待期间不锁定会话运行态）"
            );
            bar.child(
                div()
                    .id("btn-composer-usage-thread-timers")
                    .h(px(28.))
                    .flex_shrink_0()
                    .px(px(8.))
                    .rounded(theme.r_chip)
                    .bg(if thread_timers_open {
                        theme.active
                    } else {
                        theme.panel
                    })
                    .border_1()
                    .border_color(if thread_timers_open {
                        theme.brand.opacity(0.55)
                    } else {
                        theme.signal_pending.opacity(0.45)
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .capture_any_mouse_down(cx.listener(
                        |this, event: &MouseDownEvent, window, cx| {
                            if event.button == MouseButton::Left && !window.has_active_prompt() {
                                this.toggle_usage_popover(UsagePopoverKind::ThreadTimers, cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .child(
                        svg()
                            .path(IconName::Clock.path())
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(if thread_timers_open {
                                theme.brand
                            } else {
                                theme.signal_pending_ink
                            }),
                    )
                    .child(
                        div()
                            .id("usage-strip-thread-timers-label")
                            .flex_shrink_0()
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text)
                            .whitespace_nowrap()
                            .child(label),
                    ),
            )
        })
        .when(show_context_facts_capsule, |bar| {
            let label = ctx_facts.capsule_label();
            let status = ctx_facts.inspector.delivery_status;
            let dot_color = match status {
                ContextDeliveryStatus::Synced => theme.signal_success,
                ContextDeliveryStatus::Pending | ContextDeliveryStatus::ConservativeRepeat => {
                    theme.signal_pending
                }
                ContextDeliveryStatus::Unknown => theme.signal_error,
            };
            let tip = format!(
                "{} · {} — {}",
                label,
                honest_delivery_status_label(status),
                honest_delivery_status_tooltip(status)
            );
            bar.child(
                div()
                    .id("btn-composer-usage-context-facts")
                    .h(px(28.))
                    .flex_shrink_0()
                    .px(px(8.))
                    .rounded(theme.r_chip)
                    .bg(if context_facts_open {
                        theme.active
                    } else {
                        theme.panel
                    })
                    .border_1()
                    .border_color(if context_facts_open {
                        theme.brand.opacity(0.5)
                    } else {
                        theme.line
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .capture_any_mouse_down(cx.listener(
                        |this, event: &MouseDownEvent, window, cx| {
                            if event.button == MouseButton::Left && !window.has_active_prompt() {
                                this.toggle_usage_popover(UsagePopoverKind::ContextFacts, cx);
                                cx.stop_propagation();
                            }
                        },
                    ))
                    .child(
                        svg()
                            .path(IconName::Pin.path())
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(if context_facts_open {
                                theme.brand
                            } else {
                                theme.text_muted
                            }),
                    )
                    .child(div().size(px(6.)).rounded_full().bg(dot_color).flex_shrink_0())
                    .child(
                        div()
                            .id("usage-strip-context-facts-label")
                            .flex_shrink_0()
                            .font_features(theme.tabular_nums())
                            .text_size(px(theme.typo.caption_size))
                            .text_color(theme.text)
                            .whitespace_nowrap()
                            .child(label),
                    ),
            )
        })
        .when(show_long_session_controls, |bar| {
            let ls_enabled = long_session.enabled;
            let ls_active = long_session.is_active_maintenance();
            let ls_status_text = long_session.status_label();
            let ls_status_color = if !ls_enabled {
                theme.text_faint
            } else if ls_active {
                theme.signal_pending_ink
            } else {
                theme.signal_success_ink
            };
            let toggle_tip = if ls_enabled {
                "当前会话已开启超长会话优化（点击关闭，不影响其他会话）"
            } else {
                "当前会话未开启超长会话优化（点击仅对本会话开启，默认关闭）"
            };
            bar.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(
                        div()
                            .id("btn-composer-usage-long-session-toggle")
                            .h(px(30.))
                            .flex_shrink_0()
                            .px(px(6.))
                            .rounded(theme.r_control)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .tooltip(move |window, cx| {
                                Tooltip::new(toggle_tip).build(window, cx)
                            })
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_active_thread_long_session(cx);
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(theme.text_muted)
                                    .whitespace_nowrap()
                                    .child("超长会话优化"),
                            )
                            .child(mini_long_session_switch(theme, ls_enabled, ls_active))
                            .child(
                                div()
                                    .id("usage-strip-long-session-status")
                                    .flex_shrink_0()
                                    .text_size(px(theme.typo.caption_size))
                                    .text_color(ls_status_color)
                                    .whitespace_nowrap()
                                    .child(ls_status_text),
                            ),
                    )
                    .child(
                        div()
                            .id("btn-composer-usage-long-session-help")
                            .size(px(26.))
                            .flex_shrink_0()
                            .rounded(theme.r_control)
                            .when(long_session_help_open, |el| el.bg(theme.active))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(|window, cx| {
                                Tooltip::new("了解超长会话优化原理").build(window, cx)
                            })
                            .capture_any_mouse_down(cx.listener(
                                |this, event: &MouseDownEvent, window, cx| {
                                    if event.button == MouseButton::Left
                                        && !window.has_active_prompt()
                                    {
                                        this.toggle_usage_popover(
                                            UsagePopoverKind::LongSessionHelp,
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    }
                                },
                            ))
                            .child(
                                svg()
                                    .path(IconName::Info.path())
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(if long_session_help_open {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    }),
                            ),
                    ),
            )
        })
}

fn detail_section_heading(theme: &GpuiTheme, title: &'static str) -> impl IntoElement {
    div()
        .pt(px(6.))
        .pb(px(2.))
        .text_size(theme.fonts.meta())
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme.text_faint)
        .child(title)
}

fn context_facts_detail_row(
    theme: &GpuiTheme,
    font_px: Pixels,
    label: impl Into<String>,
    value: impl Into<String>,
) -> impl IntoElement {
    div()
        .w_full()
        .py(px(2.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(font_px)
                .text_color(theme.text_muted)
                .child(label.into()),
        )
        .child(
            div()
                .min_w(px(0.))
                .text_size(font_px)
                .text_color(theme.text)
                .truncate()
                .child(value.into()),
        )
}

fn detail_row(theme: &GpuiTheme, label: impl Into<String>, value: impl Into<String>) -> impl IntoElement {
    div()
        .w_full()
        .py(px(2.))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            div()
                .flex_shrink_0()
                .text_size(theme.fonts.caption())
                .text_color(theme.text_muted)
                .child(label.into()),
        )
        .child(
            div()
                .min_w(px(0.))
                .text_size(theme.fonts.caption())
                .text_color(theme.text)
                .truncate()
                .child(value.into()),
        )
}

fn meter_track(ratio: f32, height: f32, track: gpui::Hsla, fill: gpui::Hsla) -> gpui::Div {
    div()
        .w_full()
        .h(px(height))
        .rounded(px(height / 2.))
        .bg(track)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(gpui::relative(ratio.clamp(0., 1.)))
                .rounded(px(height / 2.))
                .bg(fill),
        )
}

fn progress_bar(theme: &GpuiTheme, fill_ratio: f32, tone: UsageMetricTone) -> impl IntoElement {
    meter_track(fill_ratio, 4., theme.inset, bar_fill_color(theme, tone)).my(px(3.))
}

fn quota_icon(icon: IconName, size: f32, color: gpui::Hsla) -> gpui::Svg {
    svg()
        .path(icon.path())
        .text_color(color)
        .size(px(size))
        .flex_shrink_0()
}

fn quota_hint(
    theme: &GpuiTheme,
    id: &'static str,
    text: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    let theme = theme.clone();
    let text = text.into();
    div().id(id).tooltip(move |window, cx| {
        Tooltip::new(text.clone())
            .max_w(px(320.))
            .px(px(10.))
            .py(px(7.))
            .rounded(theme.r_control)
            .bg(theme.raised)
            .border_color(theme.line_strong)
            .text_color(theme.text)
            .text_size(px(15.))
            .line_height(px(21.))
            .font_features(theme.tabular_nums())
            .build(window, cx)
    })
}

fn quota_track_color(theme: &GpuiTheme) -> gpui::Hsla {
    match theme.mode {
        ThemeMode::Dark => theme.active,
        ThemeMode::Light => gpui::rgb(0xdad6cc).into(),
    }
}

fn paint_canvas_circle(
    window: &mut Window,
    cx: f32,
    cy: f32,
    radius: f32,
    color: gpui::Hsla,
) {
    if radius <= 0.1 || color.a <= 0.005 {
        return;
    }
    let mut quad = fill(
        Bounds::new(
            point(px(cx - radius), px(cy - radius)),
            size(px(radius * 2.0), px(radius * 2.0)),
        ),
        color,
    );
    quad.corner_radii = Corners::all(px(radius));
    window.paint_quad(quad);
}

#[allow(clippy::too_many_arguments)]
fn paint_tapered_needle_wedge(
    window: &mut Window,
    tail_x: f32,
    tail_y: f32,
    head_x: f32,
    head_y: f32,
    ux: f32,
    uy: f32,
    nx: f32,
    ny: f32,
    half_w: f32,
    tip_ext: f32,
    grad_angle: f32,
    tail_color: gpui::Hsla,
    head_color: gpui::Hsla,
) {
    let mut pb = PathBuilder::fill();
    pb.move_to(point(px(tail_x), px(tail_y)));
    pb.line_to(point(px(head_x + nx * half_w), px(head_y + ny * half_w)));
    pb.line_to(point(px(head_x + ux * tip_ext), px(head_y + uy * tip_ext)));
    pb.line_to(point(px(head_x - nx * half_w), px(head_y - ny * half_w)));
    pb.close();
    if let Ok(path) = pb.build() {
        window.paint_path(
            path,
            linear_gradient(
                grad_angle,
                linear_color_stop(tail_color, 0.0),
                linear_color_stop(head_color, 1.0),
            ),
        );
    }
}

fn paint_wo191_quota_particles(
    frame: &QuotaBarRenderFrame,
    bounds: Bounds<Pixels>,
    palette: QuotaParticlePalette,
    window: &mut Window,
) {
    let x0 = f32::from(bounds.origin.x);
    let y0 = f32::from(bounds.origin.y);
    let bw = f32::from(bounds.size.width);
    let actual_track_w = (bw - frame.pad_left - QUOTA_CANVAS_PAD_RIGHT).max(20.0);
    let scale_x = actual_track_w / frame.sim_track_w.max(1.0);
    let map_x = |sim_x: f32| x0 + frame.pad_left + (sim_x - frame.pad_left) * scale_x;
    let map_y = |sim_y: f32| y0 + sim_y;

    // 1. High-energy compact 6–10px electric cutting arc at retracting edge (Dissolve)
    if let Some(arc) = frame.cutting_arc {
        let front_x = map_x(arc.front_x);
        let center_y = map_y(arc.bar_center_y);
        let ax = front_x + arc.jx;
        let ay = center_y + arc.jy;
        let intensity = arc.intensity;

        // Concentric soft warm-orange -> bright-gold -> incandescent-white arc corona
        paint_canvas_circle(
            window,
            ax,
            ay,
            arc.halo_r,
            rgb_u8_to_hsla(
                palette.arc_halo,
                intensity * if palette.is_light { 0.24 } else { 0.20 },
            ),
        );
        paint_canvas_circle(
            window,
            ax,
            ay,
            arc.halo_r * 0.62,
            rgb_u8_to_hsla(
                lerp_rgb_u8(palette.arc_halo, palette.arc_gold, 0.55),
                intensity * if palette.is_light { 0.52 } else { 0.44 },
            ),
        );
        paint_canvas_circle(
            window,
            ax,
            ay,
            arc.halo_r * 0.34,
            rgb_u8_to_hsla(palette.arc_gold, intensity * 0.82),
        );

        // Razor vertical severed seam right along the bar cut face
        let seam_h = (arc.track_h * 0.92).max(4.0);
        let mut seam = fill(
            Bounds::new(
                point(px(front_x - 0.8), px(center_y - seam_h * 0.5)),
                size(px(1.6), px(seam_h)),
            ),
            rgb_u8_to_hsla(palette.arc_core, intensity * 0.95),
        );
        seam.corner_radii = Corners::all(px(0.8));
        window.paint_quad(seam);

        // 3 high-frequency micro-flare plasma rays radiating from the arc core
        for r in 0..3 {
            let phase = arc.elapsed_ms * 0.08 + r as f32 * 2.17;
            let flare_len = 3.5 + 3.8 * (phase * 1.9).sin().abs();
            let ang = -1.25 + r as f32 * 0.95 + (phase * 2.7).sin() * 0.35;
            let mut ray = PathBuilder::stroke(px(0.85));
            ray.move_to(point(px(ax), px(ay)));
            ray.line_to(point(
                px(ax + ang.cos() * flare_len),
                px(ay + ang.sin() * flare_len),
            ));
            if let Ok(path) = ray.build() {
                let col = if r == 0 {
                    palette.arc_core
                } else {
                    palette.arc_gold
                };
                window.paint_path(path, rgb_u8_to_hsla(col, intensity * 0.72));
            }
        }

        // Pinpoint incandescent white arc core (1.85px radius)
        paint_canvas_circle(
            window,
            ax,
            ay,
            1.85,
            rgb_u8_to_hsla(palette.arc_core, intensity),
        );
    }

    // 2. Velocity-stretched tapered needle sparks + shattered micro-stars (Dissolve)
    for sp in &frame.needle_sparks {
        if sp.alpha <= 0.015 {
            continue;
        }
        let x = map_x(sp.x);
        let y = map_y(sp.y);
        let prev_x = map_x(sp.prev_x);
        let prev_y = map_y(sp.prev_y);
        let dx_frame = x - prev_x;
        let dy_frame = y - prev_y;
        let frame_len = dx_frame.hypot(dy_frame);
        let speed = sp.vx.hypot(sp.vy);
        let vel_len = (speed * sp.streak_factor).clamp(2.6, 26.0);
        let target_len = frame_len.max(vel_len);

        let (ux, uy) = if speed > 0.5 {
            (sp.vx / speed, sp.vy / speed)
        } else if frame_len > 0.05 {
            (dx_frame / frame_len, dy_frame / frame_len)
        } else {
            (1.0, 0.0)
        };
        let tail_x = x - ux * target_len;
        let tail_y = y - uy * target_len;
        let nx = -uy;
        let ny = ux;
        let grad_angle = (uy.atan2(ux).to_degrees() + 90.0).rem_euclid(360.0);

        let head_col = palette.blackbody_color(sp.heat);
        let tail_col = palette.blackbody_color((sp.heat - 0.34).max(0.0));
        let half_w = if palette.is_light {
            sp.width * 0.46
        } else {
            sp.width * 0.50
        };

        if palette.is_light {
            // Light theme: sharp copper-rimmed molten needle for high contrast on warm porcelain
            paint_tapered_needle_wedge(
                window,
                tail_x,
                tail_y,
                x,
                y,
                ux,
                uy,
                nx,
                ny,
                half_w + 0.32,
                0.7,
                grad_angle,
                rgb_u8_to_hsla(palette.weld_rim, 0.0),
                rgb_u8_to_hsla(palette.weld_rim, sp.alpha * 0.72),
            );
            paint_tapered_needle_wedge(
                window,
                tail_x,
                tail_y,
                x,
                y,
                ux,
                uy,
                nx,
                ny,
                half_w,
                0.5,
                grad_angle,
                rgb_u8_to_hsla(tail_col, 0.0),
                rgb_u8_to_hsla(head_col, sp.alpha * 0.98),
            );
            paint_canvas_circle(
                window,
                x,
                y,
                (half_w * 0.92).max(0.55),
                rgb_u8_to_hsla(palette.weld_white, sp.alpha * 0.94),
            );
        } else {
            // Dark theme: crisp blackbody incandescent needle + white-hot inner leading filament
            paint_tapered_needle_wedge(
                window,
                tail_x,
                tail_y,
                x,
                y,
                ux,
                uy,
                nx,
                ny,
                half_w,
                0.9,
                grad_angle,
                rgb_u8_to_hsla(tail_col, 0.0),
                rgb_u8_to_hsla(head_col, sp.alpha * 0.96),
            );
            if sp.heat > 0.56 {
                let mid_x = tail_x + (x - tail_x) * 0.52;
                let mid_y = tail_y + (y - tail_y) * 0.52;
                let mut fil = PathBuilder::stroke(px((sp.width * 0.42).max(0.55)));
                fil.move_to(point(px(mid_x), px(mid_y)));
                fil.line_to(point(px(x), px(y)));
                if let Ok(path) = fil.build() {
                    window.paint_path(path, rgb_u8_to_hsla(palette.weld_white, sp.alpha * 0.88));
                }
            }
            paint_canvas_circle(
                window,
                x,
                y,
                (half_w * 0.95).max(0.55),
                rgb_u8_to_hsla(
                    palette.weld_white,
                    sp.alpha * if sp.heat > 0.50 { 0.98 } else { 0.72 },
                ),
            );
        }
    }

    // 3. Soft crystallization glow at advancing solidification tip (Reassemble)
    if let Some((tip_sim_x, tip_sim_y, tip_alpha)) = frame.solid_tip {
        let tx = map_x(tip_sim_x);
        let ty = map_y(tip_sim_y);
        let env = tip_alpha * if palette.is_light { 0.36 } else { 0.62 };
        paint_canvas_circle(window, tx, ty, 11.0, rgb_u8_to_hsla(palette.reform_jade, env * 0.22));
        paint_canvas_circle(window, tx, ty, 5.8, rgb_u8_to_hsla(palette.reform_jade, env * 0.46));
        paint_canvas_circle(window, tx, ty, 2.3, rgb_u8_to_hsla(palette.reform_core, env * 0.92));
    }

    // 4. Arc-converging luminous motes & lock-in crystallization sparks (Reassemble)
    for m in &frame.reassemble_motes {
        let mx = map_x(m.x);
        let my = map_y(m.y);
        let base_col = if m.is_amber_accent {
            palette.reform_amber
        } else {
            palette.reform_jade
        };

        if let Some(snap_u) = m.post_land_u {
            let spark_alpha = (1.0 - snap_u) * if palette.is_light { 0.58 } else { 0.85 };
            let col = lerp_rgb_u8(palette.reform_core, base_col, snap_u);
            paint_canvas_circle(window, mx, my, m.radius, rgb_u8_to_hsla(col, spark_alpha));
            continue;
        }

        let fade_in = (m.u / 0.22).clamp(0.0, 1.0);
        let alpha = fade_in
            * (0.55 + 0.43 * m.u)
            * if palette.is_light { 0.88 } else { 0.95 };
        let col = if m.u > 0.78 {
            lerp_rgb_u8(base_col, palette.reform_core, ((m.u - 0.78) / 0.22) * 0.72)
        } else {
            lerp_rgb_u8(palette.reform_jade_hi, base_col, 1.0 - m.u * 0.4)
        };

        if m.trail_len >= 2 {
            let mut pb = PathBuilder::stroke(px((m.radius * 0.72).max(0.55)));
            pb.move_to(point(px(map_x(m.trail[0].0)), px(map_y(m.trail[0].1))));
            for idx in 1..usize::from(m.trail_len) {
                pb.line_to(point(px(map_x(m.trail[idx].0)), px(map_y(m.trail[idx].1))));
            }
            if let Ok(path) = pb.build() {
                window.paint_path(
                    path,
                    rgb_u8_to_hsla(
                        col,
                        alpha * if palette.is_light { 0.24 } else { 0.32 },
                    ),
                );
            }
        }

        if !palette.is_light {
            paint_canvas_circle(window, mx, my, m.radius * 2.1, rgb_u8_to_hsla(col, alpha * 0.20));
        }
        paint_canvas_circle(window, mx, my, m.radius, rgb_u8_to_hsla(col, alpha));
    }
}

fn progress_bar_with_snap(
    theme: &GpuiTheme,
    fill_ratio: f32,
    fill_color: gpui::Hsla,
    leading: bool,
    pace: QuotaPaceStatus,
    remaining_time_ratio: Option<f32>,
    snap_frame: Option<QuotaSnapFrame>,
    wo191_frame: Option<QuotaBarRenderFrame>,
) -> impl IntoElement {
    let displayed_ratio = wo191_frame
        .as_ref()
        .map(|f| f.displayed_pct / 100.0)
        .or_else(|| snap_frame.as_ref().map(|frame| frame.displayed_pct / 100.0))
        .unwrap_or(fill_ratio)
        .clamp(0.0, 1.0);
    let legacy_particles = if wo191_frame.is_none() {
        snap_frame
            .map(|frame| frame.particles)
            .filter(|list| !list.is_empty())
    } else {
        None
    };
    let gold_hex = lerp_rgb_hex(theme.palette.brand, 0xf5b342, 0.72);
    let ember_hex = lerp_rgb_hex(0xf97316, 0xef4444, 0.35);
    let ash_hex = theme.palette.text_faint;
    let palette = QuotaParticlePalette::for_theme(theme.mode);

    let ghost_band = wo191_frame.as_ref().and_then(|f| f.ghost_band);
    let specular_progress = wo191_frame.as_ref().and_then(|f| f.specular_sweep_progress);
    let height = if leading { 8. } else { 6. };

    let track_el = div()
        .relative()
        .w_full()
        .h(px(height))
        .rounded(px(height / 2.))
        .bg(quota_track_color(theme))
        .overflow_hidden()
        .when_some(ghost_band, |track, (left_pct, width_pct, opacity)| {
            let (left_col, right_col) = if palette.is_light {
                (
                    rgb_u8_to_hsla(palette.reform_jade, 0.12 * opacity),
                    rgb_u8_to_hsla(palette.reform_amber, 0.15 * opacity),
                )
            } else {
                (
                    rgb_u8_to_hsla(palette.reform_jade, 0.16 * opacity),
                    rgb_u8_to_hsla(palette.reform_amber, 0.20 * opacity),
                )
            };
            track.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(gpui::relative((left_pct / 100.0).clamp(0.0, 1.0)))
                    .w(gpui::relative((width_pct / 100.0).clamp(0.0, 1.0)))
                    .rounded(px(height / 2.))
                    .bg(linear_gradient(
                        90.0,
                        linear_color_stop(left_col, 0.0),
                        linear_color_stop(right_col, 1.0),
                    )),
            )
        })
        .child(
            div()
                .relative()
                .h_full()
                .w(gpui::relative(displayed_ratio))
                .rounded(px(height / 2.))
                .bg(fill_color)
                .overflow_hidden()
                .when_some(specular_progress, |bar_fill, sweep_u| {
                    let eased = 1.0 - (1.0 - sweep_u.clamp(0.0, 1.0)).powi(3);
                    let fade = if sweep_u < 0.18 {
                        (sweep_u / 0.18).clamp(0.0, 1.0)
                    } else if sweep_u > 0.82 {
                        ((1.0 - sweep_u) / 0.18).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    let band_left = -0.40 + eased * 1.42;
                    let (glint_a, glint_b) = if palette.is_light {
                        (
                            rgb_u8_to_hsla([255, 255, 255], 0.82 * fade),
                            rgb_u8_to_hsla([242, 187, 124], 0.56 * fade),
                        )
                    } else {
                        (
                            rgb_u8_to_hsla([218, 252, 244], 0.68 * fade),
                            rgb_u8_to_hsla([249, 224, 186], 0.76 * fade),
                        )
                    };
                    bar_fill.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(gpui::relative(band_left))
                            .w(gpui::relative(0.42))
                            .bg(linear_gradient(
                                105.0,
                                linear_color_stop(glint_a, 0.15),
                                linear_color_stop(glint_b, 0.85),
                            )),
                    )
                }),
        );

    div()
        .relative()
        .w_full()
        .flex_shrink_0()
        .child(track_el)
        .when_some(wo191_frame, |bar, frame| {
            bar.child(
                div()
                    .absolute()
                    .left(px(-QUOTA_CANVAS_PAD_LEFT))
                    .right(px(-QUOTA_CANVAS_PAD_RIGHT))
                    .top(px(-QUOTA_CANVAS_PAD_TOP))
                    .h(px(QUOTA_CANVAS_HEIGHT))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
                                paint_wo191_quota_particles(&frame, bounds, palette, window);
                            },
                        )
                        .size_full(),
                    ),
            )
        })
        .when_some(legacy_particles, |bar, particles| {
            bar.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(-8.))
                    .bottom(px(-8.))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
                                let x0 = f32::from(bounds.origin.x);
                                let y_center = f32::from(bounds.origin.y)
                                    + f32::from(bounds.size.height) * 0.5;
                                let w = f32::from(bounds.size.width);
                                if w <= 2.0 {
                                    return;
                                }
                                for p in &particles {
                                    let px_x = x0 + p.x_ratio * w - p.size_px * 0.5;
                                    let px_y = y_center + p.y_offset_px - p.size_px * 0.5;
                                    let color = quota_snap_particle_color(
                                        gold_hex, ember_hex, ash_hex, p.life, p.alpha,
                                    );
                                    let mut quad = fill(
                                        Bounds::new(
                                            point(px(px_x), px(px_y)),
                                            size(px(p.size_px), px(p.size_px)),
                                        ),
                                        color,
                                    );
                                    quad.corner_radii = Corners::all(px(p.size_px * 0.45));
                                    window.paint_quad(quad);
                                }
                            },
                        )
                        .size_full(),
                    ),
            )
        })
        .when_some(remaining_time_ratio, |bar, ratio| {
            let tip = pace.tick_tooltip(ratio);
            let opacity = if theme.mode == ThemeMode::Dark {
                0.76
            } else {
                0.80
            };
            // A wider hover target surrounds the 2 DIP line and its 1 DIP halo.
            bar.child(
                quota_hint(theme, "quota-time-tick", tip)
                    .absolute()
                    .left(gpui::relative(ratio))
                    .ml(px(-6.))
                    .w(px(12.))
                    .top(px(-4.))
                    .bottom(px(-4.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w(px(4.))
                            .h_full()
                            .p(px(1.))
                            .bg(theme.inset)
                            .rounded(px(2.))
                            .child(
                                div()
                                    .w(px(2.))
                                    .h_full()
                                    .rounded(px(1.))
                                    .bg(theme.text.opacity(opacity)),
                            ),
                    ),
            )
        })
}

/// Renders the floating account-quota or context/session-metrics detail popover above the composer
/// card (`WO-010`). Clicking anywhere outside the popover closes it immediately via
/// `on_mouse_down_out`; clicking inside (including scroll or the in-popover refresh button) keeps
/// it open.
pub fn render_usage_metrics_popover(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    kind: UsagePopoverKind,
    host_width: f32,
    max_height: f32,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let (popover_w, popover_max_h) = compute_usage_popover_bounds(kind, host_width, max_height);
    let is_quota = kind == UsagePopoverKind::Quota;
    if is_quota {
        // The task belongs to the open popover. Dropping its element state stops the timer.
        window.use_keyed_state("quota-countdown", cx, |_, cx| {
            cx.spawn(async move |weak, cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_secs(15))
                        .await;
                    if weak.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            })
        });
    }
    let popover_id = match kind {
        UsagePopoverKind::Quota => "composer-usage-quota-popover",
        UsagePopoverKind::Context => "composer-usage-context-popover",
        UsagePopoverKind::LongSessionHelp => "composer-usage-long-session-help-popover",
        UsagePopoverKind::ContextFacts => "composer-usage-context-facts-popover",
        UsagePopoverKind::ThreadTimers => "composer-usage-thread-timers-popover",
    };

    let right_aligned = matches!(
        kind,
        UsagePopoverKind::LongSessionHelp
            | UsagePopoverKind::ContextFacts
            | UsagePopoverKind::ThreadTimers
    );
    let mut card = div()
        .id(popover_id)
        .absolute()
        .bottom_full()
        .when(right_aligned, |el| el.right_0())
        .when(!right_aligned, |el| el.left_0())
        .mb(px(if is_quota { 10. } else { 6. }))
        .occlude()
        .w(px(popover_w))
        .max_h(px(popover_max_h))
        .overflow_y_scroll()
        .p(px(12.))
        .when(is_quota, |panel| {
            if popover_w < 480. {
                panel.p(px(14.))
            } else {
                panel.px(px(18.)).py(px(16.))
            }
        })
        .rounded(theme.r_shell)
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .flex()
        .flex_col()
        .gap(px(4.))
        .when(is_quota, |panel| {
            panel.child(
                div()
                    .absolute()
                    .top_0()
                    .left(theme.r_shell)
                    .right(theme.r_shell)
                    .h(px(1.))
                    .bg(theme.glass_edge),
            )
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.dismiss_usage_popover(cx);
        }));

    card = match kind {
        UsagePopoverKind::Quota => {
            let relay = crate::composer::handoff::render_quota_popover_relay_slot(theme, state, cx);
            card.child(render_quota_popover_body(theme, state, popover_w, relay, cx))
        }
        UsagePopoverKind::Context => card.child(render_context_popover_body(theme, state)),
        UsagePopoverKind::LongSessionHelp => {
            let long_session = cx
                .try_global::<ComposerLongSessionState>()
                .cloned()
                .unwrap_or_default();
            card.child(render_long_session_help_popover_body(
                theme,
                &long_session,
                cx,
            ))
        }
        UsagePopoverKind::ContextFacts => {
            let ctx_facts = cx
                .try_global::<ComposerContextFactsState>()
                .cloned()
                .unwrap_or_default();
            card.child(render_context_facts_popover_body(theme, &ctx_facts, cx))
        }
        UsagePopoverKind::ThreadTimers => {
            let thread_timers = cx
                .try_global::<ComposerThreadTimersState>()
                .cloned()
                .unwrap_or_default();
            card.child(render_thread_timers_popover_body(
                theme,
                &thread_timers,
                cx,
            ))
        }
    };

    card
}

fn render_thread_timers_popover_body(
    theme: &GpuiTheme,
    state: &ComposerThreadTimersState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let active = state.active_timers();
    let count = active.len();
    let mut rows = div().flex().flex_col().gap(px(6.));
    for (idx, timer) in active.into_iter().enumerate() {
        let timer_id = timer.id.clone();
        let thread_id = timer.thread_id.clone();
        let time_str = format_thread_timer_detail_time(timer.next_fire_at_ms);
        let status_label = match timer.state {
            ThreadTimerState::Armed => "等待中",
            ThreadTimerState::PendingDelivery => "待空闲投递",
            _ => timer.state.code(),
        };
        let status_color = match timer.state {
            ThreadTimerState::PendingDelivery => theme.signal_pending_ink,
            _ => theme.text_muted,
        };
        let msg_full = timer.message.trim().to_string();
        let msg_preview = msg_full.clone();
        let cancel_tip = format!("取消定时唤醒（{time_str}）");
        rows = rows.child(
            div()
                .id(("thread-timer-row", idx))
                .w_full()
                .px(px(8.))
                .py(px(6.))
                .rounded(theme.r_control)
                .bg(theme.panel)
                .border_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .font_features(theme.tabular_nums())
                                        .text_size(px(theme.typo.caption_size))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .whitespace_nowrap()
                                        .child(time_str),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.typo.caption_size - 1.0))
                                        .text_color(status_color)
                                        .whitespace_nowrap()
                                        .child(status_label),
                                ),
                        )
                        .child(
                            div()
                                .id(("thread-timer-msg", idx))
                                .min_w(px(0.))
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .truncate()
                                .tooltip(move |window, cx| {
                                    Tooltip::new(msg_full.clone()).build(window, cx)
                                })
                                .child(msg_preview),
                        ),
                )
                .child(
                    div()
                        .id(("btn-cancel-thread-timer", idx))
                        .size(px(22.))
                        .flex_shrink_0()
                        .rounded(theme.r_control)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.signal_error.opacity(0.16)))
                        .active(|s| s.bg(theme.signal_error.opacity(0.24)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .tooltip(move |window, cx| {
                            Tooltip::new(cancel_tip.clone()).build(window, cx)
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.cancel_thread_timer(thread_id.clone(), timer_id.clone(), cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(12.))
                                .text_color(theme.text_muted),
                        ),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::Clock.path())
                                .size(px(13.))
                                .text_color(theme.signal_pending_ink),
                        )
                        .child(
                            div()
                                .text_size(theme.fonts.meta())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(format!("定时唤醒（{count}）")),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size - 1.0))
                        .text_color(theme.text_faint)
                        .child("用户消息优先 · 不阻塞对话"),
                ),
        )
        .child(rows)
}

fn render_context_facts_popover_body(
    theme: &GpuiTheme,
    state: &ComposerContextFactsState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let font_px = wo164_ui_font_px(theme);
    let insp = &state.inspector;
    let active_tab = state.active_tab;
    let status_label = honest_delivery_status_label(insp.delivery_status);
    let status_tip = honest_delivery_status_tooltip(insp.delivery_status);
    let short_prefix = insp
        .frozen_prefix_hash
        .as_deref()
        .map(|h| h.chars().take(12).collect::<String>())
        .unwrap_or_else(|| "无（未冻结静态前缀）".to_string());
    let short_digest = insp
        .delivered_effective_digest
        .as_deref()
        .map(|h| h.chars().take(12).collect::<String>())
        .unwrap_or_else(|| "尚未确认".to_string());
    let show_agy_legacy_relay = insp.harness == HarnessKind::Agy
        && insp.agy_billing_provenance == AgyBillingProvenance::LegacyCustomPromptUnknown;
    let show_codex_tool_upgrade = insp.approval_rule_enabled
        && insp.harness == HarnessKind::Codex
        && !insp.context_proposal_tool_ready;
    let archived_editor = cx.try_global::<ArchivedFactEditorGlobal>().cloned();

    let tab_body: gpui::AnyElement = if active_tab == ContextFactsPopoverTab::PinnedFacts {
        let tid_for_rev = insp.thread_id.clone();
        let pid_for_rev = insp.workspace_id.clone();
        let budget_text = format!(
            "预算：{} / {} B · 压缩代次：第 {} 代{}",
            insp.active_facts_bytes,
            insp.max_facts_bytes,
            insp.compaction_generation.max(0),
            if insp.pending_proposals.is_empty() {
                String::new()
            } else {
                format!(" · 待审 {} 条", insp.pending_proposals.len())
            }
        );
        let facts = insp.active_facts.clone();
        let is_empty = facts.is_empty();
        let tid_relay = insp.thread_id.clone();
        let fixed_rule_banner = insp.approval_rule_enabled.then(|| {
            div()
                .id("wo164-fixed-rule-locked-card")
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.brand.opacity(0.45))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            svg()
                                .path(IconName::ShieldCheck.path())
                                .size(px(15.))
                                .text_color(theme.brand),
                        )
                        .child(
                            div()
                                .text_size(font_px)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child("系统固定规则（已锁定 · 跟随超长会话优化开关）"),
                        ),
                )
                .child(
                    div()
                        .text_size(font_px)
                        .text_color(theme.text_muted)
                        .child("模型识别关键事实或凭证用法时会弹出非阻塞审批卡，需您批准后生效；关闭「超长会话优化」即停用该规则（已批准事实保持不变）。"),
                )
                .when(show_codex_tool_upgrade, |box_el| {
                    let tid_btn = tid_relay.clone();
                    box_el.child(
                        div()
                            .id("btn-wo164-popover-codex-relay")
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(theme.r_control)
                            .bg(theme.brand)
                            .cursor_pointer()
                            .hover(|s| s.opacity(0.9))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.trigger_seamless_relay_for_thread(tid_btn.clone(), cx);
                            }))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.brand_fg)
                                    .child("换棒以启用旧 Codex 主动审批工具"),
                            ),
                    )
                })
        });

        let fact_rows: Vec<gpui::AnyElement> = facts
            .into_iter()
            .enumerate()
            .map(|(idx, fact)| {
                let fid = fact.fact_id.clone();
                let scope_tag = match fact.scope_kind {
                    FactScopeKind::Project => "项目",
                    FactScopeKind::Thread => "会话",
                };
                let tid_opt =
                    (fact.scope_kind == FactScopeKind::Thread).then(|| tid_for_rev.clone());
                let pid_opt =
                    (fact.scope_kind == FactScopeKind::Project).then(|| pid_for_rev.clone());
                let is_editing_this = archived_editor
                    .as_ref()
                    .and_then(|g| g.active_edit.as_ref())
                    .is_some_and(|e| e.fact_id == fact.fact_id);

                if is_editing_this
                    && let Some(ref editor_global) = archived_editor
                    && let Some(ref edit_state) = editor_global.active_edit
                {
                    let is_saving = edit_state.saving_op_id.is_some();
                    let current_kind = edit_state.fact_kind;
                    let err_opt = edit_state.error_message.clone();
                    return div()
                        .id(SharedString::from(format!("ctx-fact-edit-item-{idx}")))
                        .p(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.panel)
                        .border_1()
                        .border_color(theme.brand)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(font_px)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(format!(
                                    "编辑固定事实 [{scope_tag} · v{} → v{}]",
                                    edit_state.expected_revision,
                                    edit_state.expected_revision + 1
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(6.))
                                .children(
                                    [
                                        (FactKind::TaskConstraint, "约束"),
                                        (FactKind::UserVerbatim, "原话"),
                                        (FactKind::AcceptanceCriteria, "验收标准"),
                                        (FactKind::ProgressCheckpoint, "检查点"),
                                    ]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(k_i, (k, lbl))| {
                                        let active = current_kind == k;
                                        div()
                                            .id(SharedString::from(format!(
                                                "btn-ctx-fact-edit-kind-{idx}-{k_i}"
                                            )))
                                            .h(px(30.))
                                            .px(px(8.))
                                            .rounded(theme.r_chip)
                                            .bg(if active {
                                                theme.accent_soft
                                            } else {
                                                theme.inset
                                            })
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_archived_fact_edit_kind(k, cx);
                                            }))
                                            .child(
                                                div()
                                                    .text_size(font_px)
                                                    .text_color(if active {
                                                        theme.brand
                                                    } else {
                                                        theme.text_muted
                                                    })
                                                    .child(lbl),
                                            )
                                    }),
                                ),
                        )
                        .child(Input::new(&editor_global.topic_input).text_size(font_px))
                        .child(Textarea::new(&editor_global.content_textarea).text_size(font_px))
                        .when_some(err_opt, |col, err| {
                            col.child(
                                div()
                                    .text_size(font_px)
                                    .text_color(theme.signal_error_ink)
                                    .child(err),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-ctx-fact-edit-save-{idx}"
                                        )))
                                        .h(px(32.))
                                        .px(px(10.))
                                        .rounded(theme.r_control)
                                        .bg(theme.brand)
                                        .when(!is_saving, |b| {
                                            b.cursor_pointer().hover(|s| s.opacity(0.9))
                                        })
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !is_saving {
                                                this.commit_edit_archived_fact(cx);
                                            }
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.brand_fg)
                                                .child(if is_saving { "保存中…" } else { "保存" }),
                                        ),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "btn-ctx-fact-edit-cancel-{idx}"
                                        )))
                                        .h(px(32.))
                                        .px(px(10.))
                                        .rounded(theme.r_control)
                                        .bg(theme.inset)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.hover))
                                        .flex()
                                        .items_center()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_edit_archived_fact(cx);
                                        }))
                                        .child(
                                            div()
                                                .text_size(font_px)
                                                .text_color(theme.text)
                                                .child("取消"),
                                        ),
                                ),
                        )
                        .into_any_element();
                }

                let fact_for_edit = fact.clone();
                let header_label = match fact
                    .topic_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(tk) => format!(
                        "[{tk} · {scope_tag} · {} · v{}]",
                        fact.fact_kind.short_label(),
                        fact.revision
                    ),
                    None => format!(
                        "[{scope_tag} · {} · v{}]",
                        fact.fact_kind.short_label(),
                        fact.revision
                    ),
                };

                div()
                    .id(SharedString::from(format!("ctx-fact-item-{idx}")))
                    .p(px(10.))
                    .rounded(theme.r_control)
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .items_start()
                    .justify_between()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(font_px)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_muted)
                                    .child(header_label),
                            )
                            .child(
                                div()
                                    .text_size(font_px)
                                    .text_color(theme.text)
                                    .child(fact.content),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.))
                            .child(
                                div()
                                    .id(SharedString::from(format!("btn-edit-fact-{idx}")))
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .bg(theme.panel)
                                    .border_1()
                                    .border_color(theme.line)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.begin_edit_archived_fact(
                                            fact_for_edit.clone(),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::Pencil.path())
                                            .size(px(14.))
                                            .text_color(theme.text),
                                    )
                                    .child(
                                        div()
                                            .text_size(font_px)
                                            .text_color(theme.text)
                                            .child("编辑"),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("btn-revoke-fact-{idx}")))
                                    .h(px(30.))
                                    .px(px(8.))
                                    .rounded(theme.r_chip)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.hover))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.revoke_pinned_fact(
                                            fid.clone(),
                                            tid_opt.clone(),
                                            pid_opt.clone(),
                                            cx,
                                        );
                                    }))
                                    .child(
                                        svg()
                                            .path(IconName::PinOff.path())
                                            .size(px(14.))
                                            .text_color(theme.signal_error_ink),
                                    )
                                    .child(
                                        div()
                                            .text_size(font_px)
                                            .text_color(theme.signal_error_ink)
                                            .child("撤销"),
                                    ),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(font_px)
                    .text_color(theme.text_muted)
                    .child(budget_text),
            )
            .when_some(fixed_rule_banner, |col, card| col.child(card))
            .when(is_empty, |col| {
                col.child(
                    div()
                        .py(px(12.))
                        .text_size(font_px)
                        .text_color(theme.text_faint)
                        .child("当前暂无固定事实。选中消息中的关键文本后在悬浮条点击「固定事实」，或在开启超长会话优化后通过主动审批卡保留关键约束。"),
                )
            })
            .children(fact_rows)
            .into_any_element()
    } else {
        let cap_label = match insp.capability_profile {
            CapabilityProfile::Standard => "标准会话",
            CapabilityProfile::ReadOnlyReview => "只读验收已锁定",
        };
        let agy_prov_label = match insp.agy_billing_provenance {
            AgyBillingProvenance::DefaultAgentClean => "默认 Agent（1x 安全）",
            AgyBillingProvenance::LegacyCustomPromptUnknown => {
                "旧会话（曾附自定义系统提示，倍率未知）"
            }
        };
        let approval_rule_label = if insp.approval_rule_enabled {
            if insp.context_proposal_tool_ready {
                "已启用（系统固定规则生效中）"
            } else {
                "已启用（旧 Codex 需换棒激活工具）"
            }
        } else {
            "未启用（打开「超长会话优化」自动开启）"
        };
        let relay_card = show_agy_legacy_relay.then(|| {
            div()
                .mt(px(4.))
                .p(px(10.))
                .rounded(theme.r_control)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line_strong)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(font_px)
                        .text_color(theme.signal_pending_ink)
                        .child("检测到升级前的旧 Agy 会话，建议接力至纯净默认 Agent 会话。"),
                )
                .child(
                    div()
                        .id("btn-ctx-agy-legacy-relay")
                        .h(px(32.))
                        .px(px(10.))
                        .rounded(theme.r_control)
                        .bg(theme.brand)
                        .cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .flex()
                        .items_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.stage_handoff_to_default_agy(cx);
                        }))
                        .child(
                            div()
                                .text_size(font_px)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.brand_fg)
                                .child("以默认 Agent 接力"),
                        ),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(context_facts_detail_row(theme, font_px, "同步状态", status_label))
            .child(
                div()
                    .text_size(font_px)
                    .text_color(theme.text_muted)
                    .child(status_tip),
            )
            .child(context_facts_detail_row(
                theme,
                font_px,
                "主动审批规则",
                approval_rule_label,
            ))
            .child(context_facts_detail_row(
                theme,
                font_px,
                "待审提议",
                format!("{} 条", insp.pending_proposals.len()),
            ))
            .child(context_facts_detail_row(
                theme,
                font_px,
                "压缩代次",
                format!("第 {} 代", insp.compaction_generation.max(0)),
            ))
            .child(context_facts_detail_row(
                theme,
                font_px,
                "冻结前缀摘要",
                short_prefix,
            ))
            .child(context_facts_detail_row(
                theme,
                font_px,
                "最近确认摘要",
                short_digest,
            ))
            .child(context_facts_detail_row(
                theme,
                font_px,
                "能力边界",
                cap_label,
            ))
            .when(insp.harness == HarnessKind::Agy, |col| {
                col.child(context_facts_detail_row(
                    theme,
                    font_px,
                    "Agy 来源标记",
                    agy_prov_label,
                ))
            })
            .when_some(relay_card, |col, card| col.child(card))
            .into_any_element()
    };

    div()
        .id("usage-popover-context-facts-body")
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.))
        // Header + 2-tab switch ("固定事实" | "本轮上下文")
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(font_px)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("固定事实与本轮上下文"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-ctx-facts-tab-facts")
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_chip)
                                .bg(if active_tab == ContextFactsPopoverTab::PinnedFacts {
                                    theme.accent_soft
                                } else {
                                    theme.inset
                                })
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_context_facts_tab(
                                        ContextFactsPopoverTab::PinnedFacts,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(
                                            if active_tab == ContextFactsPopoverTab::PinnedFacts {
                                                theme.brand
                                            } else {
                                                theme.text_muted
                                            },
                                        )
                                        .child(format!("固定事实 ({})", insp.active_facts.len())),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-ctx-facts-tab-inspector")
                                .h(px(30.))
                                .px(px(10.))
                                .rounded(theme.r_chip)
                                .bg(if active_tab == ContextFactsPopoverTab::TurnContext {
                                    theme.accent_soft
                                } else {
                                    theme.inset
                                })
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_context_facts_tab(
                                        ContextFactsPopoverTab::TurnContext,
                                        cx,
                                    );
                                }))
                                .child(
                                    div()
                                        .text_size(font_px)
                                        .text_color(
                                            if active_tab == ContextFactsPopoverTab::TurnContext {
                                                theme.brand
                                            } else {
                                                theme.text_muted
                                            },
                                        )
                                        .child("本轮上下文"),
                                ),
                        ),
                ),
        )
        .child(tab_body)
}

fn session_io_label(usage: Option<&SessionUsageSnapshot>) -> String {
    match (
        usage.and_then(|u| u.input_tokens),
        usage.and_then(|u| u.output_tokens),
    ) {
        (Some(i), Some(o)) => {
            let reason_suffix = usage
                .and_then(|u| u.reasoning_output_tokens)
                .filter(|&r| r > 0)
                .map(|r| format!("（含思考 {}）", format_compact_tokens(r)))
                .unwrap_or_default();
            format!(
                "{} / {}{}",
                format_compact_tokens(i),
                format_compact_tokens(o),
                reason_suffix
            )
        }
        (Some(i), None) => format!("{} / 未知", format_compact_tokens(i)),
        (None, Some(o)) => format!("未知 / {}", format_compact_tokens(o)),
        (None, None) => "未知".to_string(),
    }
}

/// A positive Agy balance can round to zero permille. It has no precise value
/// to feed to the ETA, fill or dollar estimate, unlike an actual zero.
#[derive(Debug, Clone, Copy, PartialEq)]
enum QuotaBalance {
    Percent(f32),
    BelowPrecision,
    Unknown,
    Expired,
}

impl QuotaBalance {
    fn agy(bucket: &QuotaBucket) -> Self {
        if bucket.remaining_permille == 0 && bucket.remaining_percent > 0 {
            Self::BelowPrecision
        } else {
            Self::Percent(f32::from(bucket.remaining_permille.min(1000)) / 10.)
        }
    }

    fn percent(self) -> Option<f32> {
        match self {
            Self::Percent(pct) => Some(pct),
            _ => None,
        }
    }

    fn estimate(self, sample: &QuotaWindowUsageSample) -> Option<QuotaBackcalcEstimate> {
        let remaining = f64::from(self.percent()?);
        estimate_quota_backcalc(
            100. - remaining,
            remaining,
            sample.cost_usd(),
            sample.tokens,
        )
    }

    fn display(self) -> (String, String) {
        match self {
            Self::Percent(pct) => (
                format!("{}%", if pct > 0. { pct.round().max(1.) } else { 0. }),
                format!("剩余 {:.1}% · 已用 {:.1}%", pct, 100. - pct),
            ),
            Self::BelowPrecision => ("<0.1%".into(), "仍有余额，剩余不足 0.1%".into()),
            Self::Unknown => ("—".into(), "尚未收到额度占比".into()),
            Self::Expired => ("—".into(), "已过重置时间，等待更新额度".into()),
        }
    }
}

fn agy_reset_ms(bucket: &QuotaBucket) -> Option<i64> {
    bucket
        .reset_time
        .as_deref()
        .map(str::trim)
        .and_then(parse_reset_utc_ms)
}

/// Both harnesses share the same visual hierarchy, thresholds and units.
struct QuotaCard {
    key: String,
    period: String,
    group: String,
    balance: QuotaBalance,
    window_secs: u64,
    resets_at_ms: Option<i64>,
}

impl QuotaCard {
    fn balance_at(&self, now_ms: i64) -> QuotaBalance {
        if quota_window_expired(self.resets_at_ms, now_ms) {
            QuotaBalance::Expired
        } else {
            self.balance
        }
    }

    fn agy(bucket: &QuotaBucket) -> Self {
        let period = match bucket.period {
            QuotaPeriodKind::FiveHour => "5h".into(),
            QuotaPeriodKind::Weekly => "7d".into(),
            QuotaPeriodKind::Unknown => bucket.window_display_label(),
        };
        let group = match bucket.localized_group_name().as_deref() {
            Some("Claude 与 GPT 模型") => "Claude / GPT".into(),
            Some("Gemini 模型") => "Gemini".into(),
            Some(name) => name.to_owned(),
            None if bucket.period == QuotaPeriodKind::Weekly => "周上限".into(),
            None => String::new(),
        };
        Self {
            key: agy_quota_backcalc_key(bucket),
            period,
            group,
            balance: QuotaBalance::agy(bucket),
            window_secs: known_quota_window_ms(bucket.period, &bucket.window)
                .map_or(0, |ms| ms as u64 / 1000),
            resets_at_ms: agy_reset_ms(bucket),
        }
    }

    fn codex(role: &'static str, window: &CodexRateLimitWindow) -> Self {
        let mins = window.window_duration_mins;
        let period = if mins == Some(10_080) {
            "7d".into()
        } else {
            codex_window_short_label(mins, "")
        };
        let group = match (role, mins) {
            ("primary", _) => "主窗口",
            (_, Some(10_080)) => "周窗口",
            _ => "副窗口",
        };
        Self {
            key: codex_quota_backcalc_key(role),
            period,
            group: group.into(),
            balance: codex_window_remaining_percent(window).map_or(QuotaBalance::Unknown, |pct| {
                QuotaBalance::Percent(f32::from(pct))
            }),
            window_secs: mins.and_then(|m| m.checked_mul(60)).unwrap_or_default(),
            resets_at_ms: window.resets_at.and_then(normalize_unix_epoch_ms),
        }
    }

    fn pace_tooltip(
        &self,
        pace: QuotaPaceStatus,
        reset_secs: Option<u64>,
        reset_clock: Option<String>,
    ) -> String {
        if pace == QuotaPaceStatus::Exhausted {
            return reset_clock.map_or_else(
                || "额度已耗尽，等待重置".into(),
                |clock| format!("已耗尽，预计 {clock} 恢复"),
            );
        }
        if self.balance == QuotaBalance::BelowPrecision {
            return "余额不足 0.1%，暂不预测耗尽时间".into();
        }
        let Some((left, pct)) = reset_secs
            .zip(self.balance.percent())
            .filter(|_| self.window_secs > 0)
        else {
            return "等待有效的额度和窗口时间".into();
        };
        if pace == QuotaPaceStatus::Sampling {
            return "窗口已过不足 5%，暂不预测耗尽时间".into();
        }
        let rate = (100. - pct) * 3600. / (self.window_secs - left) as f32;
        if let QuotaPaceStatus::Depleting { eta_secs } = pace {
            let early = format_quota_duration(left.saturating_sub(eta_secs));
            format!("当前消耗 {rate:.1}%/h · 预计比重置提前 {early} 耗尽")
        } else {
            format!("当前消耗 {rate:.1}%/h · 重置前不会耗尽")
        }
    }
}

fn quota_signal(theme: &GpuiTheme, tone: SignalPriority) -> crate::theme::SignalColors {
    let mut signal = theme.signal(tone);
    let (bg, border) = match (theme.mode, tone) {
        (ThemeMode::Dark, SignalPriority::Error) => (0.13, 0.40),
        (ThemeMode::Dark, _) => (0.12, 0.38),
        (ThemeMode::Light, SignalPriority::Error) => (0.10, 0.36),
        (ThemeMode::Light, _) => (0.10, 0.34),
    };
    signal.bg = signal.dot.opacity(bg);
    signal.border = signal.dot.opacity(border);
    signal
}

fn render_quota_pace(
    theme: &GpuiTheme,
    pace: QuotaPaceStatus,
    tone: SignalPriority,
    signal: crate::theme::SignalColors,
    leading: bool,
    tip: String,
) -> impl IntoElement {
    let alert = matches!(
        pace,
        QuotaPaceStatus::Depleting { .. } | QuotaPaceStatus::Exhausted
    );
    let (icon, color) = match pace {
        QuotaPaceStatus::Exhausted => (IconName::Ban, signal.ink),
        QuotaPaceStatus::Sampling => (IconName::Hourglass, theme.text_faint),
        QuotaPaceStatus::Depleting { .. } => (IconName::Flame, signal.ink),
        QuotaPaceStatus::Sustainable { .. } => (IconName::CircleCheck, theme.signal_success_ink),
    };
    quota_hint(theme, "quota-pace", tip)
        .flex()
        .items_center()
        .gap(px(if leading { 6. } else { 5. }))
        .whitespace_nowrap()
        .text_color(if alert { signal.ink } else { theme.text_muted })
        .when(leading, |pill| pill.font_weight(FontWeight::MEDIUM))
        .when(leading && alert, |pill| {
            pill.px(px(8.))
                .py(px(2.))
                .rounded(theme.r_chip)
                .border_1()
                .border_color(signal.border)
                .bg(signal.bg)
                .when(tone == SignalPriority::Error, |p| {
                    p.font_weight(FontWeight::SEMIBOLD)
                })
        })
        .child(quota_icon(icon, 15., color))
        .child(pace.label(leading))
}

fn render_quota_backcalc_badge(
    theme: &GpuiTheme,
    estimate: Option<QuotaBackcalcEstimate>,
) -> impl IntoElement {
    let (label, tip, color) = match estimate {
        Some(est) => {
            let usd = |value: f64| {
                if (1.0..10.0).contains(&value) {
                    format!("${value:.2}")
                } else {
                    format_backcalc_usd(value)
                }
            };
            let label = format!(
                "{} / {}",
                usd(est.estimated_remaining_usd),
                usd(est.estimated_total_usd)
            );
            (label, est.tooltip_text, theme.text_muted)
        }
        None => ("—".into(), "本地消费待采样".into(), theme.text_faint),
    };
    quota_hint(theme, "quota-backcalc", tip)
        .flex()
        .items_center()
        .gap(px(5.))
        .text_color(color)
        .whitespace_nowrap()
        .child(quota_icon(
            IconName::CircleDollarSign,
            15.,
            theme.text_faint,
        ))
        .child(label)
}

/// Collects live numeric `(card_key, remaining_pct, is_leading)` entries for an `Agy` quota
/// snapshot so `WorkbenchShell` evaluates `>= 5%` particle animations against the exact keys
/// rendered by the quota popover (`WO-191`).
pub fn collect_agy_quota_live_entries(
    snap: &AgyQuotaSnapshot,
    model_id: Option<&str>,
    now_ms: i64,
) -> Vec<(String, f32, bool)> {
    snap.ordered_buckets_for_model(model_id)
        .into_iter()
        .enumerate()
        .filter_map(|(idx, bucket)| {
            let card = QuotaCard::agy(bucket);
            let pct = card.balance_at(now_ms).percent()?;
            Some((card.key, pct, idx == 0))
        })
        .collect()
}

/// Collects live numeric `(card_key, remaining_pct, is_leading)` entries for a `Codex` rate-limit
/// snapshot matching the exact keys rendered by the quota popover (`WO-191`).
pub fn collect_codex_quota_live_entries(
    snap: &CodexRateLimitsSnapshot,
    now_ms: i64,
) -> Vec<(String, f32, bool)> {
    [
        ("primary", snap.primary.as_ref()),
        ("secondary", snap.secondary.as_ref()),
    ]
    .into_iter()
    .filter_map(|(role, win)| win.map(|w| QuotaCard::codex(role, w)))
    .enumerate()
    .filter_map(|(idx, card)| {
        let pct = card.balance_at(now_ms).percent()?;
        Some((card.key, pct, idx == 0))
    })
    .collect()
}

fn render_quota_bucket_card(
    theme: &GpuiTheme,
    card: QuotaCard,
    leading: bool,
    pinned_external: Option<bool>,
    visual: &ComposerQuotaVisualState,
    now_ms: i64,
) -> impl IntoElement {
    let balance = card.balance_at(now_ms);
    let remaining = balance.percent();
    let reset = card.resets_at_ms.filter(|&ms| {
        ms > now_ms
            && (card.window_secs == 0
                || (ms - now_ms) as u64 <= card.window_secs.saturating_mul(1000))
    });
    let (pace, tick) = remaining.map_or((QuotaPaceStatus::Sampling, None), |pct| {
        quota_pace(pct, card.window_secs, card.resets_at_ms, now_ms)
    });
    let tone = remaining.map_or(SignalPriority::Idle, |pct| pace.priority(pct));
    let signal = quota_signal(theme, tone);
    let warning = matches!(tone, SignalPriority::Error | SignalPriority::Pending);
    let wo191_frame = visual.bar_frames.get(&card.key).cloned();
    let open_delta = visual.bar_open_deltas.get(&card.key).copied();
    let active_mode = wo191_frame
        .as_ref()
        .filter(|f| f.is_active)
        .map_or(QuotaTransitionKind::None, |f| f.mode);
    let (base_pct_text, mut pct_tip) = balance.display();
    let pct_text = match wo191_frame.as_ref().filter(|f| f.is_active) {
        Some(frame) => {
            let v = frame.displayed_pct.clamp(0.0, 100.0);
            format!("{}%", if v > 0.0 { v.round().max(1.0) } else { 0.0 })
        }
        None => base_pct_text,
    };
    if let Some(delta) = open_delta {
        pct_tip.push_str(&format!(" · 上次打开 {:.0}%", delta.prev_pct.round()));
    }
    let snap_frame = if wo191_frame.is_none() {
        remaining
            .zip(visual.snap_elapsed_secs)
            .map(|(pct, elapsed)| compute_quota_snap_state(pct, elapsed, quota_snap_seed(&card.key)))
    } else {
        None
    };
    let estimate = visual
        .backcalc_samples
        .get(&card.key)
        .and_then(|sample| balance.estimate(sample));

    let palette = QuotaParticlePalette::for_theme(theme.mode);
    let amber_accent = if theme.mode == ThemeMode::Dark {
        rgb_u8_to_hsla([242, 187, 124], 1.0)
    } else {
        rgb_u8_to_hsla([140, 74, 14], 1.0)
    };
    let jade_accent = rgb_u8_to_hsla(palette.reform_jade, 1.0);

    let reset_clock = reset
        .and_then(|ms| reset_calendar_parts(ms / 1000, true))
        .map(|(m, d, h, min)| format!("{m:02}-{d:02} {h:02}:{min:02}"));
    let reset_secs = reset
        .filter(|_| reset_clock.is_some())
        .map(|ms| (ms - now_ms) as u64 / 1000);
    let reset_tip = reset_clock.as_ref().map_or_else(
        || "重置时间待更新".into(),
        |clock| format!("重置时刻 · {clock}"),
    );
    let reset_label = reset_secs
        .map(format_quota_duration)
        .unwrap_or_else(|| "—".into());
    let pace_pill = if balance == QuotaBalance::Expired {
        div()
            .text_color(theme.text_muted)
            .child("待更新")
            .into_any_element()
    } else {
        let tip = card.pace_tooltip(pace, reset_secs, reset_clock);
        render_quota_pace(theme, pace, tone, signal, leading, tip).into_any_element()
    };

    let delta_badge = open_delta.and_then(|d| {
        let diff = (d.current_pct - d.prev_pct).round() as i32;
        if diff == 0 && d.kind == QuotaTransitionKind::None {
            return None;
        }
        let (label, fg, bg, border) = match d.kind {
            QuotaTransitionKind::Dissolve => (
                format!("{diff}% 消散"),
                amber_accent,
                amber_accent.opacity(if theme.mode == ThemeMode::Dark { 0.13 } else { 0.10 }),
                amber_accent.opacity(0.36),
            ),
            QuotaTransitionKind::Reassemble => (
                format!("+{diff}% 复原"),
                jade_accent,
                jade_accent.opacity(if theme.mode == ThemeMode::Dark { 0.14 } else { 0.10 }),
                jade_accent.opacity(0.36),
            ),
            QuotaTransitionKind::None => (
                format!("{}{diff}% 静默", if diff > 0 { "+" } else { "" }),
                theme.text_muted,
                theme.inset,
                theme.line,
            ),
        };
        Some(
            div()
                .flex_shrink_0()
                .px(px(7.))
                .py(px(1.))
                .rounded_full()
                .bg(bg)
                .border_1()
                .border_color(border)
                .text_color(fg)
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(label),
        )
    });

    let ext_badge = pinned_external.map(|matched_preferred| {
        let is_7d = visual.external_window == QuotaExternalWindow::SevenDay && matched_preferred;
        let accent = if is_7d { jade_accent } else { amber_accent };
        let label = if matched_preferred {
            "底栏外显"
        } else {
            "底栏外显·回退"
        };
        div()
            .flex_shrink_0()
            .px(px(6.))
            .py(px(1.))
            .rounded_full()
            .bg(accent.opacity(if theme.mode == ThemeMode::Dark { 0.13 } else { 0.09 }))
            .border_1()
            .border_color(accent.opacity(0.34))
            .text_color(accent)
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .child(label)
    });

    let card_border = match active_mode {
        QuotaTransitionKind::Dissolve => amber_accent.opacity(0.42),
        QuotaTransitionKind::Reassemble => jade_accent.opacity(0.42),
        QuotaTransitionKind::None => {
            if leading {
                if warning {
                    signal.border
                } else {
                    theme.line_strong
                }
            } else if pinned_external.is_some() {
                theme.line_strong
            } else {
                theme.line
            }
        }
    };
    let pct_color = match active_mode {
        QuotaTransitionKind::Dissolve => amber_accent,
        QuotaTransitionKind::Reassemble => jade_accent,
        QuotaTransitionKind::None => {
            if warning {
                signal.ink
            } else {
                theme.text
            }
        }
    };

    let has_period = !card.period.is_empty();
    let title = div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(px(5.))
        .font_weight(if leading {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::MEDIUM
        })
        .when(has_period, |title| title.child(card.period))
        .when(!card.group.is_empty(), |title| {
            let name = if has_period {
                format!("· {}", card.group)
            } else {
                card.group
            };
            title.child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(leading, |s| {
                        s.text_color(theme.text_muted)
                            .font_weight(FontWeight::NORMAL)
                    })
                    .child(name),
            )
        })
        .when_some(ext_badge, |title, badge| title.child(badge));
    div()
        .id(SharedString::from(card.key))
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .border_1()
        .border_color(card_border)
        .rounded(theme.r_control)
        .px(px(13.))
        .py(px(10.))
        .gap(px(7.))
        .when(leading, |el| {
            el.bg(theme.inset)
                .rounded(px(8.))
                .px(px(15.))
                .py(px(14.))
                .gap(px(10.))
        })
        .child(
            div()
                .flex()
                .items_baseline()
                .justify_between()
                .gap(px(if leading { 10. } else { 8. }))
                .child(title)
                .child(
                    div()
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when_some(delta_badge, |row, badge| row.child(badge))
                        .child(
                            quota_hint(theme, "quota-pct", pct_tip)
                                .flex_shrink_0()
                                .text_size(px(if leading { 24. } else { 16. }))
                                .line_height(px(if leading { 24. } else { 22. }))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(pct_color)
                                .child(pct_text),
                        ),
                ),
        )
        .when_some(remaining, |el, pct| {
            el.child(progress_bar_with_snap(
                theme,
                pct / 100.,
                signal.dot,
                leading,
                pace,
                tick,
                snap_frame,
                wo191_frame,
            ))
        })
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .flex_wrap()
                .child(pace_pill)
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            quota_hint(theme, "quota-reset", reset_tip)
                                .flex()
                                .items_center()
                                .gap(px(5.))
                                .whitespace_nowrap()
                                .text_color(theme.text_muted)
                                .child(quota_icon(IconName::Clock, 15., theme.text_faint))
                                .child(reset_label),
                        )
                        .child(render_quota_backcalc_badge(theme, estimate)),
                ),
        )
}

fn render_quota_telemetry(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    width: f32,
) -> impl IntoElement {
    let usage = state.usage.as_ref();
    let (used, limit, permille) = state.context_metrics();
    let tokens = |n: Option<u64>| n.map(format_compact_tokens).unwrap_or_else(|| "—".into());
    let token_label = format!("{}/{}", tokens(used), tokens(limit));
    let percent = |pm: Option<u16>| {
        pm.map(format_permille_percent)
            .unwrap_or_else(|| "—".into())
    };
    let cache = usage.and_then(SessionUsageSnapshot::effective_cache_hit_permille);
    let context_tip = format!(
        "上下文 {} ({token_label}) · 缓存命中 {}",
        percent(permille),
        percent(cache)
    );
    let ctx_label =
        permille.map_or_else(|| "—".into(), |pm| format!("{}%", (pm.min(1000) + 5) / 10));
    let (ink, fill) = match context_tone(permille) {
        UsageMetricTone::Danger => (theme.signal_error_ink, theme.signal_error),
        UsageMetricTone::Caution => (theme.signal_pending_ink, theme.signal_pending),
        _ => (theme.text, theme.signal_running),
    };
    let cost = usage
        .and_then(|u| {
            u.estimated_cost_micros
                .map(|m| format_cost_micros(m, !u.unpriced_models.is_empty()))
        })
        .unwrap_or_else(|| "—".into());
    let speed = usage
        .and_then(SessionUsageSnapshot::effective_speed_x10)
        .map(format_speed_x10)
        .unwrap_or_else(|| "—".into());
    let ttft = usage
        .and_then(SessionUsageSnapshot::effective_ttft_ms)
        .map(format_duration_ms)
        .unwrap_or_else(|| "—".into());
    let mut cost_tip = format!(
        "本会话估算 {cost} · 输入 / 输出 {} · 首字 {ttft} · {speed}",
        session_io_label(usage)
    );
    if let Some(u) = usage.filter(|u| !u.unpriced_models.is_empty()) {
        cost_tip.push_str(&format!(" · 未计价 {}", u.unpriced_models.join(", ")));
    }

    // Preserve both headline values on narrow hosts. Hover always exposes every reading.
    div()
        .id("quota-telemetry")
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.))
        .px(px(13.))
        .py(px(10.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .text_color(theme.text_muted)
        .whitespace_nowrap()
        .child(
            quota_hint(theme, "quota-context", context_tip)
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(8.))
                .child(quota_icon(IconName::Layers, 16., theme.text_faint))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(ink)
                        .child(ctx_label),
                )
                .when(width >= 300., |group| {
                    group.child(div().w(px(36.)).flex_shrink_0().child(meter_track(
                        f32::from(permille.unwrap_or_default()) / 1000.,
                        5.,
                        quota_track_color(theme),
                        fill,
                    )))
                })
                .when(width >= 450., |group| {
                    group.child(div().min_w_0().truncate().child(token_label))
                }),
        )
        .when(width >= 480., |bar| {
            bar.child(
                div()
                    .w(px(1.))
                    .h(px(16.))
                    .flex_shrink_0()
                    .bg(theme.line_strong),
            )
        })
        .child(
            quota_hint(theme, "quota-cost", cost_tip)
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(8.))
                .child(quota_icon(
                    IconName::CircleDollarSign,
                    16.,
                    theme.text_faint,
                ))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(cost),
                )
                .when(width >= 360., |group| {
                    group
                        .child(quota_icon(IconName::Zap, 16., theme.text_faint).ml(px(4.)))
                        .child(div().min_w_0().truncate().child(speed))
                }),
        )
}

fn quota_action(
    theme: &GpuiTheme,
    id: &'static str,
    tip: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    quota_hint(theme, id, tip)
        .size(px(32.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme.r_control)
        .border_1()
        .border_color(gpui::transparent_black())
        .hover(|s| s.bg(theme.hover).border_color(theme.line))
        .active(|s| s.bg(theme.active))
}

fn render_quota_popover_body(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
    width: f32,
    relay: Option<gpui::AnyElement>,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let now_ms = workbench_core::store::unix_epoch_ms();
    let agy = state.supports_agy_quota();
    let refreshing = agy && state.agy_quota_refreshing;
    let codex = cx
        .try_global::<ComposerCodexRateLimitsState>()
        .and_then(|s| s.snapshot.as_ref())
        .filter(|_| state.supports_codex_quota());
    let plan = codex
        .and_then(|s| s.plan_type.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|name| match name {
            "plus" => "Plus",
            "pro" => "Pro",
            "free" => "Free",
            "team" => "Team",
            _ => name,
        });
    let reached = codex.and_then(|snap| codex_reached_at(snap, now_ms));
    let windows: Vec<_> = if agy {
        state
            .agy_quota
            .iter()
            .flat_map(|snap| snap.ordered_buckets_for_model(state.model_id.as_deref()))
            .map(QuotaCard::agy)
            .collect()
    } else if let Some(snap) = codex {
        [
            ("primary", snap.primary.as_ref()),
            ("secondary", snap.secondary.as_ref()),
        ]
        .into_iter()
        .filter_map(|(role, window)| window.map(|w| QuotaCard::codex(role, w)))
        .collect()
    } else {
        Vec::new()
    };
    let refresh_tip = if refreshing {
        "正在同步…".to_string()
    } else if !agy {
        "刷新本地费用反推 · Codex 额度随引擎自动同步".into()
    } else if let Some(snap) = state.agy_quota.as_ref().filter(|s| s.fetched_at_ms > 0) {
        let age = now_ms.saturating_sub(snap.fetched_at_ms).max(0) as u64 / 1000;
        if age < 60 {
            "刷新额度 · 刚刚同步".into()
        } else {
            format!("刷新额度 · {} 前同步", format_quota_duration(age))
        }
    } else {
        "刷新额度".into()
    };
    let engine = if agy {
        "Antigravity"
    } else {
        state.harness.label()
    };
    let external_window = crate::theme::quota_external_window_preference(cx);
    let pinned_external_key: Option<(String, bool)> = if agy {
        state.agy_quota.as_ref().and_then(|snap| {
            select_agy_external_bucket(snap, state.model_id.as_deref(), external_window)
                .map(|sel| (agy_quota_backcalc_key(sel.bucket), sel.matched_preferred))
        })
    } else if let Some(snap) = codex {
        select_codex_external_window(snap, external_window)
            .map(|sel| (codex_quota_backcalc_key(sel.role), sel.matched_preferred))
    } else {
        None
    };

    let amber_accent = if theme.mode == ThemeMode::Dark {
        rgb_u8_to_hsla([242, 187, 124], 1.0)
    } else {
        rgb_u8_to_hsla([140, 74, 14], 1.0)
    };
    let jade_accent = rgb_u8_to_hsla(QuotaParticlePalette::for_theme(theme.mode).reform_jade, 1.0);
    let ext_window_switch = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .when(width >= 380., |row| {
            row.child(
                div()
                    .text_color(theme.text_muted)
                    .whitespace_nowrap()
                    .child("外显："),
            )
        })
        .child(
            quota_hint(
                theme,
                "quota-ext-window-switch",
                "切换外部会话区底栏胶囊显示的额度窗口（5h / 7d），自动持久保存",
            )
            .flex()
            .items_center()
            .p(px(2.))
            .gap(px(2.))
            .rounded(theme.r_control)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .child({
                let active = external_window == QuotaExternalWindow::FiveHour;
                div()
                    .id("btn-quota-ext-window-5h")
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .text_color(amber_accent)
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |el| {
                        el.border_1()
                            .border_color(gpui::transparent_black())
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_quota_external_window(QuotaExternalWindow::FiveHour, cx);
                    }))
                    .child("5h")
            })
            .child({
                let active = external_window == QuotaExternalWindow::SevenDay;
                div()
                    .id("btn-quota-ext-window-7d")
                    .px(px(8.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.raised)
                            .border_1()
                            .border_color(theme.line_strong)
                            .text_color(jade_accent)
                            .font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(!active, |el| {
                        el.border_1()
                            .border_color(gpui::transparent_black())
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.hover).text_color(theme.text))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_quota_external_window(QuotaExternalWindow::SevenDay, cx);
                    }))
                    .child("7d")
            }),
        );

    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(24.))
                        .flex_shrink_0()
                        .rounded(theme.r_chip)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(crate::sidebar::render_engine_badge(theme, state.harness)),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(16.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(engine),
                )
                .when_some(plan, |row, plan| {
                    row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .px(px(7.))
                            .py(px(1.))
                            .rounded(theme.r_chip)
                            .bg(theme.inset)
                            .border_1()
                            .border_color(theme.line)
                            .text_color(theme.text_muted)
                            .child(plan.to_owned()),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(4.))
                .child(ext_window_switch)
                .when(
                    agy || windows
                        .iter()
                        .any(|w| w.balance_at(now_ms).percent().is_some()),
                    |row| {
                        let id = if agy {
                            "btn-popover-refresh-agy-quota"
                        } else {
                            "btn-popover-refresh-codex-cost"
                        };
                        let icon = quota_icon(
                            IconName::RefreshCw,
                            16.,
                            if refreshing {
                                theme.text_faint
                            } else {
                                theme.text_muted
                            },
                        )
                        .when(refreshing && !theme.reduce_motion, |svg| {
                            svg.with_timed_transformation(
                                gpui::TimedTransformation::rotation(
                                    Duration::from_millis(520),
                                    gpui::Transformation::default(),
                                )
                                .with_max_fps(24.),
                            )
                        });
                        row.child(
                            quota_action(theme, id, refresh_tip)
                                .when(!refreshing, |btn| {
                                    btn.cursor_pointer().on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            if agy {
                                                this.refresh_agy_quota(true, cx);
                                            }
                                            this.trigger_quota_backcalc_refresh(true, cx);
                                        },
                                    ))
                                })
                                .child(icon),
                        )
                    },
                )
                .child(
                    quota_action(theme, "btn-popover-close-quota", "关闭")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_usage_popover(cx)))
                        .child(quota_icon(IconName::X, 16., theme.text_muted)),
                ),
        );

    let fallback = ComposerQuotaVisualState::default();
    let visual = cx
        .try_global::<ComposerQuotaVisualState>()
        .unwrap_or(&fallback);
    let mut cards = windows.into_iter().enumerate().map(|(i, card)| {
        let pinned_ext = pinned_external_key
            .as_ref()
            .filter(|(k, _)| *k == card.key)
            .map(|(_, matched)| *matched);
        render_quota_bucket_card(theme, card, i == 0, pinned_ext, visual, now_ms)
    });
    let error = state.agy_quota_error.as_deref().filter(|_| agy);
    let mut body = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(12.))
        .text_size(px(15.))
        .line_height(px(21.))
        .font_features(theme.tabular_nums())
        .text_color(theme.text)
        .child(header)
        .when_some(reached, |el, reason| {
            el.child(
                div()
                    .text_color(theme.signal_error_ink)
                    .child(format!("已触发额度限制 · {reason}")),
            )
        });
    if let Some(hero) = cards.next() {
        body = body.child(hero);
        if cards.len() > 0 {
            body = body.child(div().w_full().flex().flex_col().gap(px(8.)).children(cards));
        }
    } else if error.is_none() {
        let message = if refreshing {
            "正在同步额度…"
        } else if agy {
            "尚未获取额度，点击右上角刷新"
        } else {
            "尚未收到额度，发送消息后自动同步"
        };
        body = body.child(div().text_color(theme.text_muted).child(message));
    }
    body.when_some(error, |el, err| {
        el.child(
            div()
                .text_color(theme.signal_pending_ink)
                .child(format!("额度查询异常 · {err}")),
        )
    })
    .child(render_quota_telemetry(theme, state, width))
    // WO-149 supplies the live relay controls. None contributes no child or gap.
    .children(relay)
}

/// Renders the dedicated context/performance/cache/token-cost detail popover body (strictly
/// without account quota cards).
fn render_context_popover_body(
    theme: &GpuiTheme,
    state: &ComposerUsageMetricsState,
) -> impl IntoElement {
    let usage = state.usage.as_ref();

    // Context metrics
    let (ctx_used, ctx_window, ctx_permille) = state.context_metrics();
    let ctx_value = match (ctx_used, ctx_window, ctx_permille) {
        (Some(u), Some(w), Some(pm)) => format!(
            "{} / {} ({})",
            format_compact_tokens(u),
            format_compact_tokens(w),
            format_permille_percent(pm)
        ),
        (Some(u), None, _) => format!("{} / 未知", format_compact_tokens(u)),
        _ => "未知".to_string(),
    };

    // Performance metrics
    let ttft_value = match (
        usage.and_then(|u| u.latest_request_ttft_ms),
        usage.and_then(|u| u.ttft_ms),
    ) {
        (Some(native), Some(turn)) if native != turn => format!(
            "{}（本回合 {}）",
            format_duration_ms(native),
            format_duration_ms(turn)
        ),
        (Some(ms), _) | (_, Some(ms)) => format_duration_ms(ms),
        (None, None) => "未知".to_string(),
    };
    let speed_value = match (
        usage.and_then(|u| u.output_tokens_per_sec_x10),
        usage.and_then(|u| u.session_output_tokens_per_sec_x10),
    ) {
        (Some(cur), Some(avg)) if cur != avg => {
            format!("{}（会话均速 {}）", format_speed_x10(cur), format_speed_x10(avg))
        }
        (Some(sp), _) | (_, Some(sp)) => format_speed_x10(sp),
        (None, None) => "未知".to_string(),
    };
    let duration_value = usage
        .and_then(|u| u.turn_duration_ms)
        .or_else(|| state.turn_metrics.elapsed_secs.map(|s| s.saturating_mul(1000)))
        .map(format_duration_ms)
        .unwrap_or_else(|| "未知".to_string());

    // Cache metrics
    let cache_hit_value = match (
        usage.and_then(|u| u.latest_cache_hit_permille),
        usage.and_then(|u| u.session_cache_hit_permille),
    ) {
        (Some(latest), Some(sess)) if latest != sess => format!(
            "最近 {} · 累计 {}",
            format_permille_percent(latest),
            format_permille_percent(sess)
        ),
        (Some(pm), _) | (_, Some(pm)) => format_permille_percent(pm),
        (None, None) => "未知".to_string(),
    };
    let cache_tokens_value = match (
        usage.and_then(|u| u.cached_read_tokens),
        usage.and_then(|u| u.cached_write_tokens),
    ) {
        (Some(r), Some(w)) => format!(
            "读 {} / 写 {}",
            format_compact_tokens(r),
            format_compact_tokens(w)
        ),
        (Some(r), None) => format!("读 {} / 写 未知", format_compact_tokens(r)),
        (None, Some(w)) => format!("读 未知 / 写 {}", format_compact_tokens(w)),
        (None, None) => "未知".to_string(),
    };

    // Token breakdown & Cost
    let in_out_value = session_io_label(usage);
    let total_tokens_value = usage
        .and_then(|u| u.total_tokens)
        .map(format_compact_tokens)
        .unwrap_or_else(|| "未知".to_string());
    let has_unpriced = usage.is_some_and(|u| !u.unpriced_models.is_empty());
    let cost_total_value = usage
        .and_then(|u| u.estimated_cost_micros)
        .map(|m| format_cost_micros(m, has_unpriced))
        .unwrap_or_else(|| "未知".to_string());
    let cost_breakdown_value = usage.and_then(|u| {
        u.estimated_cost_micros?;
        let mut parts = Vec::new();
        if let Some(m) = u.input_cost_micros {
            parts.push(format!("输入 {}", format_cost_micros(m, false)));
        }
        if let Some(m) = u.cache_read_cost_micros.filter(|&v| v > 0) {
            parts.push(format!("缓存读 {}", format_cost_micros(m, false)));
        }
        if let Some(m) = u.cache_write_cost_micros.filter(|&v| v > 0) {
            parts.push(format!("缓存写 {}", format_cost_micros(m, false)));
        }
        if let Some(m) = u.output_cost_micros {
            parts.push(format!("输出 {}", format_cost_micros(m, false)));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    });
    let unpriced_note = usage
        .filter(|u| !u.unpriced_models.is_empty())
        .map(|u| format!("未定价模型（未计入总价）：{}", u.unpriced_models.join(", ")));
    let provenance_note = {
        let mut parts = Vec::new();
        if let Some(src) = usage.and_then(|u| u.data_source.as_deref()) {
            parts.push(format!("采集：{src}"));
        }
        if let Some(pricing) = usage.and_then(|u| u.pricing_table_source.as_deref()) {
            parts.push(format!("定价：{pricing}"));
        }
        if let Some(model) = usage
            .and_then(|u| u.last_model_id.as_deref())
            .or(state.model_id.as_deref())
        {
            parts.push(format!("模型：{model}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.))
        // Header row
        .child(
            div()
                .w_full()
                .pb(px(4.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(theme.fonts.ui_sm())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(usage_popover_title(UsagePopoverKind::Context)),
                ),
        )
        // 1. Context window section
        .child(detail_section_heading(theme, "上下文用量"))
        .child(detail_row(theme, "已用 / 上限", ctx_value))
        .when_some(ctx_permille, |col, pm| {
            col.child(progress_bar(
                theme,
                (pm as f32) / 1000.0,
                context_tone(Some(pm)),
            ))
        })
        // 2. Performance section
        .child(detail_section_heading(theme, "性能指标"))
        .child(detail_row(theme, "首字延迟 (TTFT)", ttft_value))
        .child(detail_row(theme, "输出速率", speed_value))
        .child(detail_row(theme, "回合耗时", duration_value))
        // 3. Cache section
        .child(detail_section_heading(theme, "缓存指标"))
        .child(detail_row(theme, "缓存命中率", cache_hit_value))
        .child(detail_row(theme, "缓存读 / 写", cache_tokens_value))
        // 4. Tokens & Cost section
        .child(detail_section_heading(theme, "Token 与费用估算"))
        .child(detail_row(theme, "输入 / 输出", in_out_value))
        .child(detail_row(theme, "累计总 Token", total_tokens_value))
        .child(detail_row(theme, "估算费用 (USD)", cost_total_value))
        .when_some(cost_breakdown_value, |col, breakdown| {
            col.child(
                div()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_faint)
                    .child(breakdown),
            )
        })
        .when_some(unpriced_note, |col, note| {
            col.child(
                div()
                    .text_size(theme.fonts.meta())
                    .text_color(theme.signal_pending_ink)
                    .child(note),
            )
        })
        .when_some(provenance_note, |col, note| {
            col.child(
                div()
                    .pt(px(4.))
                    .border_t_1()
                    .border_color(theme.line)
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_faint)
                    .child(note),
            )
        })
}

fn render_long_session_help_item(
    theme: &GpuiTheme,
    index: &'static str,
    heading: &'static str,
    body: String,
) -> impl IntoElement {
    div()
        .w_full()
        .p(px(8.))
        .rounded(theme.r_control)
        .bg(theme.inset)
        .border_1()
        .border_color(theme.line)
        .flex()
        .items_start()
        .gap(px(8.))
        .child(
            div()
                .size(px(20.))
                .mt(px(1.))
                .flex_shrink_0()
                .rounded_full()
                .bg(theme.active)
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme.typo.caption_size))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(index),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(heading),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child(body),
                ),
        )
}

fn render_long_session_help_popover_body(
    theme: &GpuiTheme,
    state: &ComposerLongSessionState,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let policy = state.policy.clone().normalized();
    let threshold_pct = policy.compact_threshold_permille / 10;
    let relay_count = policy.seamless_relay_after_compactions;
    let badge_text = if state.enabled {
        match state.phase {
            LongSessionPhase::Draining { .. } => "已开启 · 排空中",
            LongSessionPhase::Compacting { .. } => "已开启 · 压缩中",
            LongSessionPhase::Normal | LongSessionPhase::ReadyForSeamlessRelay { .. } => "已开启",
        }
    } else {
        "未开启"
    };
    let (badge_bg, badge_border, badge_fg) = if !state.enabled {
        (theme.inset, theme.line, theme.text_muted)
    } else if state.is_active_maintenance() {
        (
            theme.signal_pending.opacity(0.14),
            theme.signal_pending.opacity(0.55),
            theme.signal_pending_ink,
        )
    } else {
        (
            theme.signal_success.opacity(0.14),
            theme.signal_success.opacity(0.55),
            theme.signal_success_ink,
        )
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(8.))
        // Header row
        .child(
            div()
                .w_full()
                .pb(px(6.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.ui_sm_size))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .truncate()
                        .child(usage_popover_title(UsagePopoverKind::LongSessionHelp)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.))
                        .py(px(2.))
                        .rounded_full()
                        .bg(badge_bg)
                        .border_1()
                        .border_color(badge_border)
                        .text_size(px(theme.typo.caption_size))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(badge_fg)
                        .whitespace_nowrap()
                        .child(badge_text),
                ),
        )
        // 3 concise plain-language explanations with live policy thresholds
        .child(render_long_session_help_item(
            theme,
            "1",
            "安全点自动压缩",
            format!(
                "上下文达到 {threshold_pct}% 时，先等手头子任务收尾，再通过引擎官方 /compact 自动压缩，并自动带入最新工作区事实摘要（零代理、零封号风险）。"
            ),
        ))
        .child(render_long_session_help_item(
            theme,
            "2",
            "无感换棒",
            format!(
                "累计压缩满 {relay_count} 次后，界面仍显示压缩中，但底层悄悄切换为全新清醒会话，完整保留聊天历史与子会话监听，既防长聊跑偏又大幅省缓存费。"
            ),
        ))
        .child(render_long_session_help_item(
            theme,
            "3",
            "非抢占收件箱",
            "会话忙碌时收到的外部控制消息先入信箱排队，等当前步完成后再有序投递，不半道打断思路。"
                .to_string(),
        ))
        // Footer row with Settings -> Background jump action
        .child(
            div()
                .w_full()
                .pt(px(6.))
                .border_t_1()
                .border_color(theme.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(theme.typo.caption_size))
                        .text_color(theme.text_muted)
                        .child("全局触发阈值可在 设置 → 后台与托盘 调整"),
                )
                .child(
                    div()
                        .id("btn-long-session-help-open-settings")
                        .flex_shrink_0()
                        .px(px(10.))
                        .h(px(28.))
                        .rounded(theme.r_control)
                        .bg(theme.inset)
                        .border_1()
                        .border_color(theme.line_strong)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_usage_popover(cx);
                            this.open_settings(
                                Some(crate::settings::SettingsSection::Background),
                                cx,
                            );
                        }))
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .whitespace_nowrap()
                                .child("调整参数"),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{CostSource, QuotaPeriodKind};

    fn build_usage_strip_summary_at(
        state: &ComposerUsageMetricsState,
        codex_rate_limits: Option<&CodexRateLimitsSnapshot>,
        now_ms: i64,
    ) -> UsageStripSummary {
        build_usage_strip_summary_at_for_window(
            state,
            codex_rate_limits,
            QuotaExternalWindow::FiveHour,
            now_ms,
        )
    }

    #[test]
    fn empty_state_renders_honest_dashes_without_fabricating_zeroes() {
        let agy_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            ..Default::default()
        };
        let summary = build_usage_strip_summary(&agy_empty);
        assert!(agy_empty.supports_agy_quota());
        assert_eq!(summary.quota_item.as_ref().map(|i| i.text.as_str()), Some("额度 —"));
        assert_eq!(
            summary.quota_tooltip_text.as_deref(),
            Some("额度 —（点击展开账户额度）")
        );
        assert_eq!(summary.context_items.len(), 2);
        assert_eq!(summary.context_items[0].text, "上下文 —");
        assert_eq!(summary.context_items[1].text, "费用 —");
        assert!(summary.context_tooltip_text.contains("性能 —"));
        assert!(summary.context_tooltip_text.contains("缓存 —"));
        assert!(summary.context_tooltip_text.contains("点击展开上下文与会话明细"));
        assert_eq!(summary.items.len(), 3);
        assert_eq!(summary.items[0].text, "额度 —");
        assert_eq!(summary.items[1].text, "上下文 —");
        assert_eq!(summary.items[2].text, "费用 —");

        let codex_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        let codex_summary = build_usage_strip_summary(&codex_empty);
        assert!(!codex_empty.supports_agy_quota());
        assert!(codex_summary.quota_item.is_none());
        assert!(codex_summary.quota_tooltip_text.is_none());
        assert_eq!(codex_summary.context_items.len(), 2);
        assert_eq!(codex_summary.items.len(), 2);
        assert_eq!(codex_summary.items[0].text, "上下文 —");
        assert_eq!(codex_summary.items[1].text, "费用 —");

        let remote_agy_empty = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            is_remote: true,
            ..Default::default()
        };
        assert!(!remote_agy_empty.supports_agy_quota());
        assert!(build_usage_strip_summary(&remote_agy_empty).quota_item.is_none());
    }

    #[test]
    fn reset_countdown_truncates_at_unit_boundaries() {
        for (secs, expected) in [
            (6 * 86_400 + 5 * 3600 + 3599, "6d5h"),
            (2 * 86_400, "2d"),
            (86_400, "1d"),
            (86_399, "23h59m"),
            (4 * 3600 + 12 * 60 + 59, "4h12m"),
            (3 * 3600, "3h"),
            (3600, "1h"),
            (3599, "59m"),
            (25 * 60, "25m"),
            (60, "1m"),
            (59, "即将重置"),
            (0, "即将重置"),
            (-10, "即将重置"),
        ] {
            assert_eq!(format_reset_countdown(secs), expected, "{secs}s");
        }
    }

    #[test]
    fn reset_time_normalizes_fractional_seconds_and_source_offsets() {
        for raw in [
            "2026-12-26T02:44:20Z",
            "2026-12-26T02:44:20.999Z",
            "2026-12-26T10:44:20+08:00",
            "2026-12-25T21:44:20-05:00",
        ] {
            assert_eq!(parse_reset_utc_secs(raw), Some(1_798_253_060), "{raw}");
            assert_eq!(
                format_reset_time_at(Some(raw), 1_797_716_660, Some(8 * 3600)),
                "12-26 10:44 · 6d5h"
            );
        }
    }

    #[test]
    fn reset_time_crosses_year_and_month_without_shifting_countdown() {
        assert_eq!(
            format_reset_time_at(
                Some("2026-12-31T20:30:00Z"),
                1_798_749_000 - 60,
                Some(8 * 3600)
            ),
            "01-01 04:30 · 1m"
        );
        assert_eq!(
            format_reset_time_at(Some("2026-03-01T02:15:00Z"), 1_772_331_300, Some(-5 * 3600)),
            "02-28 21:15 · 即将重置"
        );
    }

    #[test]
    fn reset_time_preserves_invalid_input_and_handles_missing_values() {
        assert_eq!(format_reset_time_display(None), "未知");
        assert_eq!(format_reset_time_display(Some("")), "未知");
        assert_eq!(format_reset_time_display(Some("  ")), "未知");
        for raw in [
            "2026年12月20日T上午04时",
            "2026-12-20T04:41:26时",
            "2026-12-20T04:41:26",
            "2026-12-20T04:41:26.Z",
            "2026-12-20T04:41:26+24:00",
            "2026-02-29T04:41:26Z",
        ] {
            assert_eq!(format_reset_time_display(Some(raw)), raw);
        }
    }

    #[test]
    fn populated_agy_state_formats_all_five_indicators_accurately() {
        let state = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            is_remote: false,
            turn_metrics: TurnMetrics {
                elapsed_secs: Some(12),
                context_used_tokens: Some(100_000),
                context_window_tokens: Some(1_000_000),
            },
            usage: Some(SessionUsageSnapshot {
                context_used_tokens: Some(100_000),
                context_window_tokens: Some(1_000_000),
                context_usage_permille: Some(100),
                input_tokens: Some(100_000),
                uncached_input_tokens: Some(20_000),
                cached_read_tokens: Some(80_000),
                cached_write_tokens: Some(0),
                output_tokens: Some(1_500),
                reasoning_output_tokens: Some(500),
                total_tokens: Some(101_500),
                latest_cache_hit_permille: Some(800),
                session_cache_hit_permille: Some(800),
                ttft_ms: Some(1_200),
                latest_request_ttft_ms: Some(1_100),
                output_tokens_per_sec_x10: Some(845),
                session_output_tokens_per_sec_x10: Some(845),
                session_timed_output_tokens: Some(1_500),
                session_timed_output_ms: Some(17_751),
                turn_duration_ms: Some(12_000),
                estimated_cost_micros: Some(94_500),
                input_cost_micros: Some(60_000),
                cache_read_cost_micros: Some(12_000),
                cache_write_cost_micros: Some(0),
                output_cost_micros: Some(22_500),
                cost_source: Some(CostSource::PublicPrice),
                pricing_table_source: Some("models-dev.json".into()),
                unpriced_models: Vec::new(),
                request_count: 1,
                last_model_id: Some("gemini-4-neon".into()),
                data_source: Some("agy ACP + 原生轨迹/DB".into()),
            }),
            agy_quota: Some(AgyQuotaSnapshot {
                fetched_at_ms: 1_797_661_156_400,
                description: None,
                source: "agy --print=/usage".into(),
                buckets: vec![
                    QuotaBucket {
                        id: "gemini-5h".into(),
                        group_name: Some("Gemini Models".into()),
                        group_order: 0,
                        window: "5h".into(),
                        period: QuotaPeriodKind::FiveHour,
                        remaining_permille: 240,
                        used_percent: 76,
                        remaining_percent: 24,
                        reset_time: Some("2026-12-20T04:41:26Z".into()),
                        description: None,
                    },
                    QuotaBucket {
                        id: "gemini-weekly".into(),
                        group_name: Some("Gemini Models".into()),
                        group_order: 0,
                        window: "weekly".into(),
                        period: QuotaPeriodKind::Weekly,
                        remaining_permille: 950,
                        used_percent: 5,
                        remaining_percent: 95,
                        reset_time: Some("2026-12-26T02:44:20Z".into()),
                        description: None,
                    },
                ],
            }),
            agy_quota_refreshing: false,
            agy_quota_error: None,
        };

        let summary = build_usage_strip_summary_at(&state, None, 1_797_741_686_000 - 60_000);
        assert_eq!(summary.items.len(), 3);
        assert_eq!(summary.items[0].text, "额度 24% (5h)");
        assert_eq!(summary.items[0].tone, UsageMetricTone::Caution);
        assert_eq!(summary.quota_remaining_permille, Some(240));
        assert_eq!(
            summary.quota_item.as_ref().map(|i| i.text.as_str()),
            Some("额度 24% (5h)")
        );
        assert_eq!(summary.context_items.len(), 2);
        assert_eq!(summary.context_items[0].text, "上下文 10% (100k/1.0M)");
        assert_eq!(summary.context_items[1].text, "费用 $0.095");
        assert_eq!(summary.context_usage_permille, Some(100));
        assert!(
            summary
                .context_tooltip_text
                .contains("首字 1.1s · 84.5 tok/s · 12s")
        );
        assert!(summary.context_tooltip_text.contains("缓存 80%"));
        let reset = Some("2026-12-20T04:41:26Z");
        // The transcript uses the same system zone. A different reference year forces a full date.
        let local = workbench_core::store::format_transcript_timestamp_label(1_797_741_686_000, 0);
        let expected = format!("{} · ", local.strip_prefix("2026-").unwrap());
        assert!(format_reset_time_display(reset).starts_with(expected.as_str()));
        assert_eq!(
            format_reset_time_at(reset, 1_797_741_686 - 25 * 60, None),
            format!("{expected}25m")
        );
        // P1-7 / WO-010: Narrow / short viewport popover bounds must strictly honor viewport limits
        // for both independent popovers.
        let (nw, nh) = compute_usage_popover_bounds(UsagePopoverKind::Context, 240.0, 160.0);
        assert_eq!(nw, 240.0);
        assert_eq!(nh, 160.0);
        let (ww, wh) = compute_usage_popover_bounds(UsagePopoverKind::Context, 720.0, 320.0);
        assert_eq!(ww, 440.0);
        assert_eq!(wh, 320.0);
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::Quota, 720.0, 320.0),
            (480.0, 320.0)
        );
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::Quota, 240.0, 160.0),
            (240.0, 160.0)
        );
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::Context, -10.0, -5.0),
            (0.0, 0.0)
        );
    }

    #[test]
    fn usage_popover_kind_toggle_mutual_exclusion_and_unsupported_session_guard() {
        // Opening Quota from closed state on local agy.
        let m1 = next_menu_after_usage_trigger(None, UsagePopoverKind::Quota, true);
        assert_eq!(m1, Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota)));
        assert_eq!(
            resolve_active_usage_popover(m1, true),
            Some(UsagePopoverKind::Quota)
        );

        // Switching directly from Quota to Context (mutually exclusive).
        let m2 = next_menu_after_usage_trigger(m1, UsagePopoverKind::Context, true);
        assert_eq!(
            m2,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context))
        );
        assert_eq!(
            resolve_active_usage_popover(m2, true),
            Some(UsagePopoverKind::Context)
        );

        // Switching back from Context to Quota.
        let m3 = next_menu_after_usage_trigger(m2, UsagePopoverKind::Quota, true);
        assert_eq!(m3, Some(ComposerPopupMenu::Usage(UsagePopoverKind::Quota)));

        // Clicking the same active trigger closes cleanly.
        assert_eq!(
            next_menu_after_usage_trigger(m3, UsagePopoverKind::Quota, true),
            None
        );
        assert_eq!(
            next_menu_after_usage_trigger(m2, UsagePopoverKind::Context, true),
            None
        );

        // Switching from another composer menu (e.g. Model) opens the requested usage popover.
        assert_eq!(
            next_menu_after_usage_trigger(
                Some(ComposerPopupMenu::Model),
                UsagePopoverKind::Context,
                false
            ),
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context))
        );

        // Non-agy / remote sessions cannot open Quota, and an already-open Quota resolves to None.
        assert_eq!(
            next_menu_after_usage_trigger(None, UsagePopoverKind::Quota, false),
            None
        );
        assert_eq!(resolve_active_usage_popover(m1, false), None);
        // Context popover remains fully available on non-agy / remote sessions.
        assert_eq!(
            resolve_active_usage_popover(m2, false),
            Some(UsagePopoverKind::Context)
        );
    }

    #[test]
    fn usage_popover_mouse_down_out_dismisses_only_usage_popovers() {
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(Some(ComposerPopupMenu::Usage(
                UsagePopoverKind::Quota
            ))),
            None
        );
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(Some(ComposerPopupMenu::Usage(
                UsagePopoverKind::Context
            ))),
            None
        );
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(Some(ComposerPopupMenu::Model)),
            Some(ComposerPopupMenu::Model)
        );
        assert_eq!(next_menu_after_usage_popover_mouse_down_out(None), None);
    }

    #[test]
    fn usage_popovers_are_distinct_isolated_and_capture_ordered_against_reopen_race() {
        assert_eq!(usage_popover_title(UsagePopoverKind::Quota), "账户额度（agy）");
        assert_eq!(
            usage_popover_title(UsagePopoverKind::Context),
            "上下文与会话明细"
        );
        assert_ne!(
            usage_popover_title(UsagePopoverKind::Quota),
            usage_popover_title(UsagePopoverKind::Context)
        );

        // Verify the two popover bodies stay strictly isolated from each other.
        let usage_bar_src = include_str!("usage_bar.rs");
        let prod_end = usage_bar_src
            .find("#[cfg(test)]")
            .expect("usage_bar.rs test module");
        let prod = &usage_bar_src[..prod_end];
        let quota_fn_start = prod
            .find("fn render_quota_popover_body(")
            .expect("render_quota_popover_body");
        let context_fn_start = prod
            .find("fn render_context_popover_body(")
            .expect("render_context_popover_body");
        let quota_body = &prod[quota_fn_start..context_fn_start];
        let context_body = &prod[context_fn_start..];

        assert!(quota_body.contains("render_quota_bucket_card"));
        assert!(quota_body.contains("btn-popover-refresh-agy-quota"));
        assert!(quota_body.contains("this.refresh_agy_quota(true, cx)"));
        assert!(!quota_body.contains("上下文用量"));
        assert!(!quota_body.contains("Token 与费用估算"));

        // WO-016: The session-bottom status bar must NOT render the external right-hand
        // `刷新额度` button; manual refresh lives exclusively inside the quota popover.
        let bar_fn_start = prod
            .find("pub fn render_usage_metrics_bar(")
            .expect("render_usage_metrics_bar");
        let bar_body = &prod[bar_fn_start..quota_fn_start];
        assert!(
            !bar_body.contains("btn-composer-refresh-agy-quota"),
            "status bar must not render external btn-composer-refresh-agy-quota button"
        );
        assert!(
            !prod.contains("btn-composer-refresh-agy-quota"),
            "external btn-composer-refresh-agy-quota button must be removed from production source"
        );

        assert!(context_body.contains("上下文用量"));
        assert!(context_body.contains("性能指标"));
        assert!(context_body.contains("缓存指标"));
        assert!(context_body.contains("Token 与费用估算"));
        assert!(!context_body.contains("render_quota_bucket_card"));
        assert!(!context_body.contains("btn-popover-refresh-agy-quota"));

        // Verify outside-click dismiss + anti-reopen capture ordering invariant:
        // 1. Both triggers intercept left mouse-down in capture phase with `stop_propagation()`.
        // 2. Popover mounts `on_mouse_down_out` calling `dismiss_usage_popover`.
        // 3. `render_usage_metrics_bar` is mounted BEFORE `render_usage_metrics_popover` in
        //    `composer/mod.rs` so GPUI capture dispatch always hits the trigger before
        //    `on_mouse_down_out`.
        assert!(prod.contains("btn-composer-usage-quota-toggle"));
        assert!(prod.contains("btn-composer-usage-context-toggle"));
        assert!(prod.contains(".capture_any_mouse_down("));
        assert!(prod.contains(".on_mouse_down_out("));
        assert!(prod.contains("this.dismiss_usage_popover(cx)"));

        let composer_src = include_str!("mod.rs");
        let composer_prod_end = composer_src
            .find("#[cfg(test)]")
            .unwrap_or(composer_src.len());
        let composer_prod = &composer_src[..composer_prod_end];
        let bar_pos = composer_prod
            .find("usage_bar::render_usage_metrics_bar(")
            .expect("render_usage_metrics_bar call");
        let popover_pos = composer_prod
            .find("usage_bar::render_usage_metrics_popover(")
            .expect("render_usage_metrics_popover call");
        assert!(
            bar_pos < popover_pos,
            "usage metrics bar must mount before popover so trigger capture runs before on_mouse_down_out"
        );
    }

    #[test]
    fn wo_091_dynamic_quota_switches_by_active_harness_and_formats_codex_windows() {
        let codex_snap = CodexRateLimitsSnapshot {
            limit_id: Some("codex".into()),
            plan_type: Some("pro".into()),
            rate_limit_reached_type: None,
            primary: Some(CodexRateLimitWindow {
                used_percent: Some(64),
                resets_at: Some(1_798_253_060),
                window_duration_mins: Some(300),
            }),
            secondary: Some(CodexRateLimitWindow {
                used_percent: Some(22),
                resets_at: Some(1_798_771_460),
                window_duration_mins: Some(10_080),
            }),
        };

        // 1. Local Codex with snapshot shows Codex primary remaining % & short window label.
        let codex_state = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        assert!(!codex_state.supports_agy_quota());
        assert!(codex_state.supports_codex_quota());
        assert!(codex_state.has_codex_quota_data(Some(&codex_snap)));
        assert!(codex_state.supports_quota_popover(Some(&codex_snap)));
        let codex_summary =
            build_usage_strip_summary_at(&codex_state, Some(&codex_snap), 1_798_253_000_000);
        assert_eq!(
            codex_summary
                .quota_item
                .as_ref()
                .map(|i| (i.text.as_str(), i.tone)),
            Some(("额度 36% (5h)", UsageMetricTone::Muted))
        );
        assert_eq!(
            usage_popover_title_for_harness(UsagePopoverKind::Quota, HarnessKind::Codex),
            "账户额度（Codex）"
        );

        // 2. Local Codex without snapshot omits quota cleanly (never fabricates 0%).
        let codex_none = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        assert!(!codex_none.has_codex_quota_data(None));
        assert!(!codex_none.supports_quota_popover(None));
        assert!(
            build_usage_strip_summary_with_codex_limits(&codex_none, None)
                .quota_item
                .is_none()
        );

        // 3. Local Pi hides quota strip even if Codex/Agy snapshots exist in memory.
        let pi_state = ComposerUsageMetricsState {
            harness: HarnessKind::Pi,
            ..Default::default()
        };
        assert!(!pi_state.supports_agy_quota());
        assert!(!pi_state.supports_codex_quota());
        assert!(!pi_state.supports_quota_popover(Some(&codex_snap)));
        assert!(
            build_usage_strip_summary_with_codex_limits(&pi_state, Some(&codex_snap))
                .quota_item
                .is_none()
        );

        // 4. Remote Codex hides local Codex quota.
        let remote_codex = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            is_remote: true,
            ..Default::default()
        };
        assert!(!remote_codex.supports_quota_popover(Some(&codex_snap)));
        assert!(
            build_usage_strip_summary_with_codex_limits(&remote_codex, Some(&codex_snap))
                .quota_item
                .is_none()
        );

        // 5. Codex window helpers & WO-084 local timezone + countdown formatting.
        assert_eq!(
            codex_window_remaining_percent(codex_snap.primary.as_ref().unwrap()),
            Some(36)
        );
        assert_eq!(
            codex_window_remaining_percent(codex_snap.secondary.as_ref().unwrap()),
            Some(78)
        );
        assert_eq!(codex_window_short_label(Some(300), "主窗口"), "5h");
        assert_eq!(codex_window_short_label(Some(10_080), "副窗口"), "周");
        assert_eq!(codex_window_display_label(Some(300), "主窗口"), "5 小时窗口");
        assert_eq!(codex_window_display_label(Some(10_080), "副窗口"), "周窗口");
        assert_eq!(
            format_codex_reset_time_at(Some(1_798_253_060), 1_797_716_660, Some(8 * 3600)),
            "12-26 10:44 · 6d5h"
        );
        assert_eq!(
            format_codex_reset_time_at(Some(1_798_253_060), 1_798_253_020, Some(8 * 3600)),
            "12-26 10:44 · 即将重置"
        );
        assert_eq!(format_codex_reset_time_display(None), "未知");
    }

    const NOW_MS: i64 = 1_798_000_000_000;
    const FIVE_HOURS: u64 = 18_000;

    fn pace_after(remaining: f32, elapsed_ms: i64) -> (QuotaPaceStatus, Option<f32>) {
        let reset = NOW_MS + FIVE_HOURS as i64 * 1000 - elapsed_ms;
        quota_pace(remaining, FIVE_HOURS, Some(reset), NOW_MS)
    }

    #[test]
    fn wo_148_exhaustion_hides_tick_even_with_missing_time() {
        assert_eq!(
            pace_after(0.0, 6_480_000),
            (QuotaPaceStatus::Exhausted, None)
        );
        assert_eq!(
            quota_pace(-1.0, 0, None, NOW_MS).0,
            QuotaPaceStatus::Exhausted
        );
    }

    #[test]
    fn wo_148_expired_zero_waits_for_a_new_snapshot_but_missing_reset_is_exhausted() {
        for reset in [NOW_MS - 1, NOW_MS] {
            assert_eq!(
                quota_pace(0.0, FIVE_HOURS, Some(reset), NOW_MS),
                (QuotaPaceStatus::Sampling, None)
            );
        }
        for reset in [None, Some(NOW_MS + 1)] {
            assert_eq!(
                quota_pace(0.0, FIVE_HOURS, reset, NOW_MS),
                (QuotaPaceStatus::Exhausted, None)
            );
        }
    }

    #[test]
    fn wo_148_codex_expiry_suppresses_stale_card_balance_strip_and_limit_reason() {
        let state = ComposerUsageMetricsState::default();
        let window = CodexRateLimitWindow {
            used_percent: Some(100),
            resets_at: Some(NOW_MS / 1000),
            window_duration_mins: Some(300),
        };
        let card = QuotaCard::codex("primary", &window);
        let mut snap = CodexRateLimitsSnapshot {
            primary: Some(window),
            rate_limit_reached_type: Some("primary".into()),
            ..Default::default()
        };
        let sample = QuotaWindowUsageSample {
            cost_micros: 2_000_000,
            tokens: 1_000,
            reset_at_ms: None,
        };
        assert_eq!(card.balance_at(NOW_MS - 1).percent(), Some(0.));
        assert!(card.balance_at(NOW_MS - 1).estimate(&sample).is_some());
        assert_eq!(codex_reached_at(&snap, NOW_MS - 1), Some("primary"));
        for now in [NOW_MS, NOW_MS + 15_000] {
            let balance = card.balance_at(now);
            assert_eq!(balance, QuotaBalance::Expired);
            assert_eq!(balance.display().0, "—");
            assert_eq!(balance.percent(), None);
            assert!(balance.estimate(&sample).is_none());
            assert_eq!(codex_reached_at(&snap, now), None);
            let summary = build_usage_strip_summary_at(&state, Some(&snap), now);
            assert_eq!(summary.quota_item.unwrap().text, "额度 待更新");
            assert_eq!(summary.quota_remaining_permille, None);
        }
        // A different exhausted window without a deadline is still authoritative.
        snap.secondary = Some(CodexRateLimitWindow {
            used_percent: Some(100),
            ..Default::default()
        });
        assert!(codex_reached_at(&snap, NOW_MS).is_some());
    }

    #[test]
    fn wo_148_agy_tiny_positive_is_distinct_from_zero_and_expiry() {
        let (remaining_permille, used_percent, remaining_percent) =
            QuotaBucket::percentages_from_remaining_fraction(0.0004).unwrap();
        let mut bucket = QuotaBucket {
            id: "gemini-5h".into(),
            group_name: None,
            group_order: 0,
            window: "5h".into(),
            period: QuotaPeriodKind::FiveHour,
            remaining_permille,
            used_percent,
            remaining_percent,
            reset_time: Some("2026-12-26T02:44:20.345Z".into()),
            description: None,
        };
        let reset = 1_798_253_060_345;
        let card = QuotaCard::agy(&bucket);
        let tiny = card.balance_at(reset - 1);
        assert_eq!(tiny, QuotaBalance::BelowPrecision);
        assert_eq!(tiny.display().0, "<0.1%");
        assert_eq!(tiny.percent(), None);
        assert!(
            card.pace_tooltip(QuotaPaceStatus::Sampling, Some(1), None)
                .contains("不足 0.1%")
        );
        assert_eq!(card.balance_at(reset), QuotaBalance::Expired);
        let state = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            agy_quota: Some(AgyQuotaSnapshot {
                buckets: vec![bucket.clone()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let before = build_usage_strip_summary_at(&state, None, reset - 1);
        assert_eq!(before.quota_item.unwrap().text, "额度 <0.1% (5h)");
        let after = build_usage_strip_summary_at(&state, None, reset);
        assert_eq!(after.quota_item.unwrap().text, "额度 待更新");
        bucket.remaining_percent = 0;
        bucket.used_percent = 100;
        assert_eq!(
            QuotaCard::agy(&bucket).balance_at(reset - 1).percent(),
            Some(0.)
        );
    }

    #[test]
    fn wo_148_non_finite_balances_never_signal_exhaustion_or_show_a_tick() {
        for pct in [f32::NEG_INFINITY, f32::INFINITY, f32::NAN] {
            assert_eq!(
                pace_after(pct, 9_000_000),
                (QuotaPaceStatus::Sampling, None)
            );
        }
    }

    #[test]
    fn wo_148_tick_tooltip_defers_forecasts_until_five_percent() {
        for elapsed in [540_000, 720_000, 899_999] {
            let (pace, tick) = pace_after(80., elapsed);
            let tip = pace.tick_tooltip(tick.expect("tick starts at 3%"));
            assert!(!tip.contains("耗尽"));
            if elapsed == 720_000 {
                assert_eq!(tip, "时间基线 · 还剩 96% 时间");
            }
        }
        let (pace, tick) = pace_after(80., 900_000);
        assert!(pace.tick_tooltip(tick.unwrap()).contains("提前耗尽"));
    }

    #[test]
    fn wo_148_time_tick_starts_at_three_percent_independently_of_sampling() {
        assert_eq!(pace_after(96.0, 539_999), (QuotaPaceStatus::Sampling, None));
        assert_eq!(
            pace_after(96.0, 540_000),
            (QuotaPaceStatus::Sampling, Some(0.97))
        );
        assert_eq!(pace_after(96.0, 899_999).0, QuotaPaceStatus::Sampling);
        assert_eq!(
            pace_after(96.0, 900_000),
            (
                QuotaPaceStatus::Sustainable {
                    projected_remaining_pct: 20.0
                },
                Some(0.95)
            )
        );
    }

    #[test]
    fn wo_148_sustainable_projects_unused_share_and_handles_zero_burn() {
        let (status, tick) = pace_after(72.0, 6_480_000);
        let QuotaPaceStatus::Sustainable {
            projected_remaining_pct,
        } = status
        else {
            panic!("expected sustainable pace, got {status:?}");
        };
        assert!((projected_remaining_pct - 22.2222).abs() < 0.001);
        assert_eq!(tick, Some(0.64));
        assert_eq!(status.label(true), "充裕 · 重置余 22%");
        assert_eq!(status.label(false), "充裕");
        assert_eq!(
            pace_after(100.0, 9_000_000).0,
            QuotaPaceStatus::Sustainable {
                projected_remaining_pct: 100.0
            }
        );
        // Running out exactly at reset is sustainable.
        assert_eq!(
            pace_after(50.0, 9_000_000).0,
            QuotaPaceStatus::Sustainable {
                projected_remaining_pct: 0.0
            }
        );
        // Agy reports tenths of a percent. The same boundary must hold at that precision.
        assert_eq!(
            pace_after(91.7, 1_494_000).0,
            QuotaPaceStatus::Sustainable {
                projected_remaining_pct: 0.0
            }
        );
    }

    #[test]
    fn wo_148_depleting_eta_uses_elapsed_time_and_current_remaining_quota() {
        let (tight, tick) = pace_after(28.0, 6_480_000);
        assert_eq!(tight, QuotaPaceStatus::Depleting { eta_secs: 2_520 });
        assert_eq!(tight.label(true), "~42m 耗尽");
        assert_eq!(tight.priority(28.), SignalPriority::Pending);
        assert_eq!(tight.priority(12.), SignalPriority::Error);
        assert_eq!(
            QuotaPaceStatus::Depleting { eta_secs: 1500 }.priority(28.),
            SignalPriority::Error
        );
        assert_eq!(
            QuotaPaceStatus::Depleting { eta_secs: 1501 }.priority(28.),
            SignalPriority::Pending
        );
        assert_eq!(tick, Some(0.64));
        let (longer, _) = pace_after(50.0, 8_100_000);
        assert_eq!(longer, QuotaPaceStatus::Depleting { eta_secs: 8_100 });
        assert_eq!(longer.label(false), "~2h 15m 耗尽");
    }

    #[test]
    fn wo_148_compact_countdowns_round_minutes_and_show_weekly_resets() {
        assert_eq!(format_quota_duration(59), "<1m");
        assert_eq!(format_quota_duration(89), "1m");
        assert_eq!(format_quota_duration(90), "2m");
        assert_eq!(format_quota_duration(3_599), "1h");
        assert_eq!(format_quota_duration(11_520), "3h 12m");
        assert_eq!(format_quota_duration(277_200), "3d 5h");
        assert_eq!(format_quota_duration(604_800), "7d");
        let weekly = quota_pace(60.0, 604_800, Some(NOW_MS + 302_400_000), NOW_MS);
        assert_eq!(
            weekly,
            (
                QuotaPaceStatus::Sustainable {
                    projected_remaining_pct: 20.0
                },
                Some(0.5)
            )
        );
    }

    #[test]
    fn wo_148_unknown_period_does_not_borrow_the_analytics_fallback() {
        assert_eq!(
            known_quota_window_ms(QuotaPeriodKind::Unknown, "rolling"),
            None
        );
        assert_eq!(known_quota_window_ms(QuotaPeriodKind::Unknown, "0h"), None);
        assert_eq!(
            known_quota_window_ms(QuotaPeriodKind::Unknown, "30m"),
            Some(1_800_000)
        );
        assert_eq!(
            known_quota_window_ms(QuotaPeriodKind::Weekly, "weekly"),
            Some(604_800_000)
        );
        assert_eq!(normalize_unix_epoch_ms(1_798_000_000), Some(NOW_MS));
        assert_eq!(normalize_unix_epoch_ms(NOW_MS + 345), Some(NOW_MS + 345));
        assert_eq!(normalize_unix_epoch_ms(0), None);
        assert_eq!(
            parse_reset_utc_ms("2026-12-26T02:44:20.345Z"),
            Some(1_798_253_060_345)
        );
        assert_eq!(parse_reset_utc_ms("2026-02-29T00:00:00Z"), None);
    }

    #[test]
    fn wo_148_invalid_or_stale_data_cannot_produce_forecasts_or_ticks() {
        for reset in [
            None,
            Some(-1),
            Some(NOW_MS - 1),
            Some(NOW_MS),
            Some(i64::MAX),
        ] {
            assert_eq!(
                quota_pace(15.0, FIVE_HOURS, reset, NOW_MS),
                (QuotaPaceStatus::Sampling, None)
            );
        }
        let reset = Some(NOW_MS + 1_000);
        for secs in [0, u64::MAX] {
            assert_eq!(
                quota_pace(15.0, secs, reset, NOW_MS),
                (QuotaPaceStatus::Sampling, None)
            );
        }
        assert_eq!(
            quota_pace(15.0, FIVE_HOURS, reset, i64::MIN),
            (QuotaPaceStatus::Sampling, None)
        );
    }

    #[test]
    fn wo_101_quota_snap_animation_erodes_from_full_to_remaining_and_stops_cleanly() {
        let seed = quota_snap_seed("agy:0:gemini-5h:5h");
        let remaining = 34.0;

        // 1. t = 0.0 starts at full 100% bar and is not yet finished.
        let start = compute_quota_snap_state(remaining, 0.0, seed);
        assert!((start.displayed_pct - 100.0).abs() < 1e-4);
        assert!(!start.is_finished);

        // 2. Mid-erosion frames lie strictly inside (remaining, 100.0) and emit deterministic particles.
        let mid_early = compute_quota_snap_state(remaining, 0.35, seed);
        let mid_late = compute_quota_snap_state(remaining, 0.65, seed);
        assert!(mid_early.displayed_pct > remaining && mid_early.displayed_pct < 100.0);
        assert!(mid_late.displayed_pct > remaining && mid_late.displayed_pct < mid_early.displayed_pct);
        assert!(!mid_early.is_finished);
        assert!(!mid_late.is_finished);
        assert!(!mid_early.particles.is_empty());
        assert!(!mid_late.particles.is_empty());
        for p in mid_early.particles.iter().chain(mid_late.particles.iter()) {
            assert!((2.0..=4.0).contains(&p.size_px), "particle size out of bounds: {}", p.size_px);
            assert!((0.0..=1.0).contains(&p.alpha), "particle alpha out of bounds: {}", p.alpha);
            assert!((0.0..=1.0).contains(&p.life), "particle life out of bounds: {}", p.life);
        }
        // Determinism check: identical inputs produce identical output.
        assert_eq!(mid_late, compute_quota_snap_state(remaining, 0.65, seed));

        // 3. Tail drift phase (0.95s..1.45s): bar has settled on remaining_pct while tail particles fade.
        let tail = compute_quota_snap_state(remaining, 1.15, seed);
        assert!((tail.displayed_pct - remaining).abs() < 1e-4);
        assert!(!tail.is_finished);
        assert!(!tail.particles.is_empty());

        // 4. At or past 1.45s: settles cleanly on remaining_pct, zero active particles, finished = true.
        for done_t in [QUOTA_SNAP_TOTAL_SECS, 1.5, 5.0] {
            let done = compute_quota_snap_state(remaining, done_t, seed);
            assert!((done.displayed_pct - remaining).abs() < 1e-4);
            assert!(done.particles.is_empty());
            assert!(done.is_finished);
        }

        // 5. Full 100% remaining bar never erodes and emits zero particles.
        for t in [0.0, 0.35, 0.85, 1.45] {
            let full = compute_quota_snap_state(100.0, t, seed);
            assert!((full.displayed_pct - 100.0).abs() < 1e-4);
            assert!(full.particles.is_empty());
            assert!(full.is_finished);
        }
    }

    #[test]
    fn wo_101_quota_backcalc_estimates_remaining_and_total_or_falls_back_honestly() {
        // 1. Standard case: 20% used, $4.00 spent -> total ~$20.0, remaining ~$16.0.
        let est = estimate_quota_backcalc(20.0, 80.0, 4.00, 2_100_000)
            .expect("valid backcalc estimate");
        assert!((est.estimated_total_usd - 20.0).abs() < 1e-6);
        assert!((est.estimated_remaining_usd - 16.0).abs() < 1e-6);
        assert_eq!(est.short_label, "约剩 $16.0 / 总 $20.0");
        assert!(est.tooltip_text.contains("$4.00"));
        assert!(est.tooltip_text.contains("2.1M tok"));
        assert!(est.tooltip_text.contains("按已用 20% 反推窗口总额约 $20.0"));

        // 2. Prompt example: 21% used, $3.30 spent, 2.1M tok -> 约剩 $12.4 / 总 $15.7.
        let ex = estimate_quota_backcalc(21.0, 79.0, 3.30, 2_100_000)
            .expect("example backcalc estimate");
        assert_eq!(ex.short_label, "约剩 $12.4 / 总 $15.7");
        assert_eq!(
            ex.tooltip_text,
            "本窗口本地已耗 $3.30（2.1M tok），按已用 21% 反推窗口总额约 $15.7（仅供参考）"
        );

        // 3. Large dollar values (>= $100) round cleanly to integers so the label never wraps.
        let large = estimate_quota_backcalc(25.0, 75.0, 40.0, 12_000_000)
            .expect("large backcalc estimate");
        assert_eq!(large.short_label, "约剩 $120 / 总 $160");

        // 4. Honest fallback (None -> UI renders `反推待采样`) when used_pct < 1% or spend < $0.01.
        assert!(estimate_quota_backcalc(0.0, 100.0, 4.00, 1_000_000).is_none());
        assert!(estimate_quota_backcalc(0.9, 99.1, 4.00, 1_000_000).is_none());
        assert!(estimate_quota_backcalc(20.0, 80.0, 0.0, 0).is_none());
        assert!(estimate_quota_backcalc(20.0, 80.0, 0.009, 50_000).is_none());
        assert!(estimate_quota_backcalc(f64::NAN, 80.0, 4.00, 100).is_none());

        // 5. Model family matching & window bounds fallback behavior.
        let gemini = QuotaModelFamily::from_group_name(Some("Gemini Models"));
        assert_eq!(gemini, QuotaModelFamily::Gemini);
        assert!(gemini.matches_model("gemini-2.5-pro"));
        assert!(!gemini.matches_model("claude-opus-4-6"));
        assert!(!gemini.matches_model("gpt-5.4"));

        let claude_gpt = QuotaModelFamily::from_group_name(Some("Claude and GPT Models"));
        assert_eq!(claude_gpt, QuotaModelFamily::ClaudeAndGpt);
        assert!(claude_gpt.matches_model("claude-sonnet-4-5"));
        assert!(claude_gpt.matches_model("gpt-5.4"));
        assert!(claude_gpt.matches_model("o1-mini"));
        assert!(claude_gpt.matches_model("o3-pro"));
        assert!(claude_gpt.matches_model("openai/o4-mini"));
        assert!(!claude_gpt.matches_model("gemini-2.5-flash"));

        let now_ms = 1_798_000_000_000_i64;
        let reset_ms = now_ms + 2 * 3_600_000;
        let (start, end) = resolve_quota_window_bounds(Some(reset_ms), QUOTA_FIVE_HOUR_MS, now_ms);
        assert_eq!(start, reset_ms - QUOTA_FIVE_HOUR_MS);
        assert_eq!(end, now_ms + 1);
        let (fb_start, fb_end) = resolve_quota_window_bounds(None, QUOTA_WEEKLY_MS, now_ms);
        assert_eq!(fb_start, now_ms - QUOTA_WEEKLY_MS);
        assert_eq!(fb_end, now_ms + 1);
    }

    #[test]
    fn wo_104_scheme_a_slim_footer_and_wo_101_quota_popover_compatibility() {
        // 1. Threshold highlighting for Scheme A footer meters (context >= 70%, quota <= 20%).
        assert_eq!(context_tone(Some(699)), UsageMetricTone::Muted);
        assert_eq!(context_tone(Some(700)), UsageMetricTone::Caution);
        assert_eq!(context_tone(Some(900)), UsageMetricTone::Danger);
        assert_eq!(quota_tone(69), UsageMetricTone::Muted);
        assert_eq!(quota_tone(80), UsageMetricTone::Caution);
        assert_eq!(quota_tone(92), UsageMetricTone::Danger);

        // 2. Slimmed footer contains ONLY core 3 meters (quota?, context, cost); secondary perf
        //    & cache metrics stay out of `items` while remaining in hover tooltip & detail popover.
        let state = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            usage: Some(SessionUsageSnapshot {
                context_used_tokens: Some(360_000),
                context_window_tokens: Some(500_000),
                context_usage_permille: Some(720),
                latest_request_ttft_ms: Some(1_800),
                output_tokens_per_sec_x10: Some(712),
                latest_cache_hit_permille: Some(954),
                estimated_cost_micros: Some(1_250_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let summary = build_usage_strip_summary(&state);
        let ids: Vec<&str> = summary.items.iter().map(|i| i.id).collect();
        assert_eq!(
            ids,
            vec!["usage-strip-quota", "usage-strip-context", "usage-strip-cost"]
        );
        assert_eq!(summary.context_items[0].tone, UsageMetricTone::Caution);
        assert_eq!(summary.context_usage_permille, Some(720));
        assert!(summary.context_tooltip_text.contains("首字 1.8s"));
        assert!(summary.context_tooltip_text.contains("缓存 95.4%"));

        // 3. Static compatibility guard: WO-101 Thanos-snap + backcalc wiring & SVG `.text_color`
        //    must remain 100% intact in `usage_bar.rs`.
        let raw = include_str!("usage_bar.rs");
        let prod = raw.split("#[cfg(test)]").next().expect("prod section");
        assert!(prod.contains("btn-composer-usage-quota-toggle"));
        assert!(prod.contains("btn-composer-usage-context-toggle"));
        assert!(prod.contains("btn-composer-usage-cost-toggle"));
        assert!(prod.contains("this.on_quota_popover_toggled(cx)"));
        assert!(prod.contains("ComposerQuotaVisualState"));
        assert!(prod.contains("compute_quota_snap_state("));
        assert!(prod.contains("progress_bar_with_snap("));
        assert!(prod.contains("render_quota_backcalc_badge("));
        assert!(prod.contains("window.paint_quad("));

        let mut cursor = 0usize;
        while let Some(rel) = prod[cursor..].find("svg()") {
            let start = cursor + rel;
            let mut end = (start + 260).min(prod.len());
            while end < prod.len() && !prod.is_char_boundary(end) {
                end += 1;
            }
            let snippet = &prod[start..end];
            assert!(
                snippet.contains(".text_color("),
                "svg() near byte {start} in usage_bar.rs must set explicit .text_color(...): {snippet}"
            );
            cursor = start + 5;
        }
    }

    #[test]
    fn wo_127_usage_bar_exposes_per_thread_toggle_and_help_popover_for_local_threads_only() {
        // 1. Visibility: existing local thread shows toggle & help; remote & unsaved draft hide them.
        let local_off = ComposerLongSessionState {
            thread_id: Some("thr-local-1".into()),
            enabled: false,
            phase: LongSessionPhase::Normal,
            policy: LongSessionPolicyConfig::default(),
        };
        assert!(local_off.is_visible(false));
        assert!(!local_off.is_visible(true), "remote session must hide long-session controls");
        assert_eq!(local_off.status_label(), "未开");
        assert!(!local_off.is_active_maintenance());

        let draft_no_thread = ComposerLongSessionState {
            thread_id: None,
            enabled: false,
            phase: LongSessionPhase::Normal,
            policy: LongSessionPolicyConfig::default(),
        };
        assert!(
            !draft_no_thread.is_visible(false),
            "unsaved new-session draft must hide per-thread toggle"
        );

        // 2. Status labels for enabled, draining, and compacting phases.
        let local_on = ComposerLongSessionState {
            enabled: true,
            ..local_off.clone()
        };
        assert_eq!(local_on.status_label(), "已开");
        assert!(!local_on.is_active_maintenance());

        let local_draining = ComposerLongSessionState {
            phase: LongSessionPhase::Draining {
                usage_permille: 780,
                active_children: 2,
            },
            ..local_on.clone()
        };
        assert_eq!(local_draining.status_label(), "排空中");
        assert!(local_draining.is_active_maintenance());

        let local_compacting = ComposerLongSessionState {
            phase: LongSessionPhase::Compacting { usage_permille: 860 },
            ..local_on.clone()
        };
        assert_eq!(local_compacting.status_label(), "压缩中");
        assert!(local_compacting.is_active_maintenance());

        // 3. Popover state transitions & remote suppression for UsagePopoverKind::LongSessionHelp.
        let open_help = next_menu_after_usage_trigger_with_long_session(
            None,
            UsagePopoverKind::LongSessionHelp,
            true,
            true,
        );
        assert_eq!(
            open_help,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::LongSessionHelp))
        );
        assert_eq!(
            resolve_active_usage_popover_with_long_session(open_help, true, true),
            Some(UsagePopoverKind::LongSessionHelp)
        );
        // Switching to remote or unsaved draft auto-suppresses LongSessionHelp.
        assert_eq!(
            resolve_active_usage_popover_with_long_session(open_help, true, false),
            None
        );
        assert_eq!(
            next_menu_after_usage_trigger_with_long_session(
                None,
                UsagePopoverKind::LongSessionHelp,
                true,
                false,
            ),
            None
        );
        // Mutual exclusion with Context & Quota + click-again toggle-off + mouse-down-out close.
        let switched_ctx = next_menu_after_usage_trigger_with_long_session(
            open_help,
            UsagePopoverKind::Context,
            true,
            true,
        );
        assert_eq!(
            switched_ctx,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::Context))
        );
        assert_eq!(
            next_menu_after_usage_trigger_with_long_session(
                open_help,
                UsagePopoverKind::LongSessionHelp,
                true,
                true,
            ),
            None
        );
        assert_eq!(
            next_menu_after_usage_popover_mouse_down_out(open_help),
            None
        );
        assert_eq!(
            usage_popover_title(UsagePopoverKind::LongSessionHelp),
            "超长会话优化（仅当前会话）"
        );
        assert_eq!(
            compute_usage_popover_bounds(UsagePopoverKind::LongSessionHelp, 600.0, 320.0),
            (440.0, 320.0)
        );

        // 4. Static wiring guard: per-thread toggle, `?` help trigger, settings jump & explicit svg color.
        let raw = include_str!("usage_bar.rs");
        let prod = raw.split("#[cfg(test)]").next().expect("prod section");
        assert!(prod.contains("btn-composer-usage-long-session-toggle"));
        assert!(prod.contains("btn-composer-usage-long-session-help"));
        assert!(prod.contains("btn-long-session-help-open-settings"));
        assert!(prod.contains("composer-usage-long-session-help-popover"));
        assert!(prod.contains("this.toggle_active_thread_long_session(cx)"));
        assert!(prod.contains("UsagePopoverKind::LongSessionHelp"));
        assert!(prod.contains("SettingsSection::Background"));
    }

    #[test]
    fn wo152_cold_start_initial_snapshot_restores_tps_cost_and_quota_backcalc() {
        use workbench_core::model::{
            AgyQuotaSnapshot, CodexRateLimitWindow, CodexRateLimitsSnapshot, QuotaBucket,
            WorkbenchStore,
        };
        use workbench_core::store::WorkbenchDb;

        let now = 1_798_250_000_000_i64;
        let mut db = WorkbenchDb::open_in_memory().unwrap();
        let proj = db
            .open_or_create_project("/tmp/wo152-ui-restore", now)
            .unwrap();
        let thread = db
            .create_thread(
                &proj.id,
                "冷恢复展示验证",
                HarnessKind::Agy,
                Some("gemini-4-neon-high"),
                None,
                Some("native-agy-ui-152"),
                now + 10,
            )
            .unwrap();

        let mut usage = SessionUsageSnapshot {
            context_used_tokens: Some(120_000),
            context_window_tokens: Some(1_000_000),
            context_usage_permille: Some(120),
            input_tokens: Some(120_000),
            output_tokens: Some(2_500),
            total_tokens: Some(122_500),
            latest_request_ttft_ms: Some(900),
            turn_duration_ms: Some(18_000),
            estimated_cost_micros: Some(315_000),
            cost_source: Some(CostSource::PublicPrice),
            request_count: 2,
            ..Default::default()
        };
        usage.record_output_speed_sample(1_000, 10_000); // 100.0 tok/s
        usage.record_output_speed_sample(1_500, 10_000); // 150.0 tok/s latest, 125.0 avg
        db.update_thread_usage_metrics(&thread.id, &usage).unwrap();

        let bucket = QuotaBucket {
            id: "gemini-5h".into(),
            group_name: Some("Gemini Models".into()),
            group_order: 0,
            window: "5h".into(),
            period: QuotaPeriodKind::FiveHour,
            remaining_permille: 600,
            used_percent: 40,
            remaining_percent: 60,
            reset_time: Some("2099-12-26T10:00:00Z".into()),
            description: None,
        };
        let backcalc_key = agy_quota_backcalc_key(&bucket);
        let agy_quota = AgyQuotaSnapshot {
            fetched_at_ms: now + 20,
            description: None,
            source: "agy --print=/usage".into(),
            buckets: vec![bucket],
        };
        db.save_last_agy_quota(&agy_quota, now + 20).unwrap();

        let codex_rl = CodexRateLimitsSnapshot {
            limit_id: Some("codex".into()),
            plan_type: Some("pro".into()),
            rate_limit_reached_type: None,
            primary: Some(CodexRateLimitWindow {
                used_percent: Some(50),
                resets_at: Some((now + 18_000_000) / 1_000),
                window_duration_mins: Some(300),
            }),
            secondary: None,
        };
        db.save_last_codex_rate_limits(Some(&codex_rl), now + 25)
            .unwrap();
        db.record_live_quota_backcalc_delta(
            &[
                (backcalc_key.clone(), Some(now + 18_000_000), Some(now)),
                (
                    codex_quota_backcalc_key("primary"),
                    Some(now + 18_000_000),
                    Some(now),
                ),
            ],
            4_000_000, // $4.00 at 40% used => ~$10.00 estimated window total
            800_000,
            now + 30,
        )
        .unwrap();

        let initial = db.load_initial_snapshot(20, now + 100).unwrap();
        let mut store = WorkbenchStore::empty_for_persistence();
        store.apply_initial_snapshot(initial);
        store.active_thread_id = Some(thread.id.clone());

        let restored = store
            .active_thread_usage()
            .expect("active thread usage hydrated from initial snapshot");
        assert_eq!(restored.output_tokens_per_sec_x10, Some(1_500));
        assert_eq!(restored.session_output_tokens_per_sec_x10, Some(1_250));
        assert_eq!(restored.estimated_cost_micros, Some(315_000));
        assert_eq!(store.agy_quota, Some(agy_quota.clone()));
        assert_eq!(store.codex_rate_limits, Some(codex_rl.clone()));

        let persisted_sample = store
            .quota_backcalc_samples
            .get(&backcalc_key)
            .copied()
            .expect("persisted backcalc sample hydrated");
        let est = estimate_quota_backcalc(
            40.0,
            60.0,
            persisted_sample.cost_usd(),
            persisted_sample.tokens,
        )
        .expect("backcalc estimate from persisted sample");
        assert!((est.estimated_total_usd - 10.0).abs() < 0.05);
        assert!((est.estimated_remaining_usd - 6.0).abs() < 0.05);

        let ui_state = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            is_remote: false,
            turn_metrics: TurnMetrics {
                elapsed_secs: Some(18),
                context_used_tokens: Some(120_000),
                context_window_tokens: Some(1_000_000),
            },
            usage: Some(restored.clone()),
            agy_quota: store.agy_quota.clone(),
            agy_quota_refreshing: false,
            agy_quota_error: None,
        };
        let summary = build_usage_strip_summary_at(&ui_state, store.codex_rate_limits.as_ref(), now + 100);
        assert_eq!(summary.items[0].text, "额度 60% (5h)");
        assert_eq!(summary.items[2].text, "费用 $0.315");
        assert!(summary.context_tooltip_text.contains("150 tok/s"));
    }

    /// WO-160 T-15b: Composer paste guard intercepts suspected secrets BEFORE draft/FTS5,
    /// provides 3 user actions for third-party secrets, and hard-blocks `P4D_SESSION_TOKEN`
    /// with ZERO verbatim paste bypass!
    #[test]
    fn wo160_t15b_composer_paste_guard_three_actions_and_host_token_hard_block() {
        use crate::composer::{
            ComposerPasteGuardAction, ComposerPasteGuardDecision, PendingPasteGuardState,
            classify_composer_paste_text, resolve_paste_guard_action,
        };

        // 1. Clean text passes straight through.
        assert_eq!(
            classify_composer_paste_text("请帮我重构 crates/core 的测试模块", &[]),
            ComposerPasteGuardDecision::Allow
        );

        // 2. Third-party secret (synthetic fake GitHub PAT) triggers WarnThirdPartySecret with
        //    all 3 user choices (InsertEnvRef, OpenCredentialGuide, PasteVerbatim, Cancel).
        let fake_gh = format!("{}{}", "ghp_", "0123456789abcdef0123456789abcdef0123");
        let decision = classify_composer_paste_text(&format!("use token {fake_gh}"), &[]);
        let pending_third_party = match decision {
            ComposerPasteGuardDecision::WarnThirdPartySecret {
                rule_id,
                masked_preview,
                suggested_env_ref,
                original_text,
            } => {
                assert_eq!(rule_id, "github_pat");
                assert_eq!(suggested_env_ref, "$GITHUB_TOKEN");
                assert!(!masked_preview.contains(&fake_gh));
                PendingPasteGuardState {
                    rule_id,
                    masked_preview,
                    suggested_env_ref,
                    original_text: Some(original_text),
                    is_host_token: false,
                }
            }
            other => panic!("expected WarnThirdPartySecret, got {other:?}"),
        };
        assert_eq!(
            resolve_paste_guard_action(&pending_third_party, ComposerPasteGuardAction::Cancel),
            Ok(None)
        );
        assert_eq!(
            resolve_paste_guard_action(&pending_third_party, ComposerPasteGuardAction::InsertEnvRef),
            Ok(Some("$GITHUB_TOKEN".to_string()))
        );
        assert_eq!(
            resolve_paste_guard_action(
                &pending_third_party,
                ComposerPasteGuardAction::OpenCredentialGuide
            ),
            Ok(None)
        );
        assert_eq!(
            resolve_paste_guard_action(
                &pending_third_party,
                ComposerPasteGuardAction::PasteVerbatim
            ),
            Ok(Some(format!("use token {fake_gh}")))
        );

        // 3. Host control-plane token (`P4D_SESSION_TOKEN` or active bearer hex) is HARD-BLOCKED
        //    with ZERO verbatim paste bypass!
        let active_token = "9f8e7d6c5b4a39281716151413121110fedcba9876543210abcdef0123456789";
        let host_decision = classify_composer_paste_text(
            &format!("P4D_SESSION_TOKEN={active_token}"),
            &[active_token],
        );
        let pending_host = match host_decision {
            ComposerPasteGuardDecision::HardBlockHostToken {
                rule_id,
                masked_preview,
            } => {
                assert!(!masked_preview.contains(active_token));
                PendingPasteGuardState {
                    rule_id,
                    masked_preview,
                    suggested_env_ref: String::new(),
                    original_text: None,
                    is_host_token: true,
                }
            }
            other => panic!("expected HardBlockHostToken, got {other:?}"),
        };
        assert!(
            resolve_paste_guard_action(&pending_host, ComposerPasteGuardAction::PasteVerbatim)
                .is_err(),
            "host control token MUST NOT have a verbatim paste bypass"
        );
        assert_eq!(
            resolve_paste_guard_action(&pending_host, ComposerPasteGuardAction::Cancel),
            Ok(None)
        );
    }

    /// WO-160 T-16: Minimal 3-entry UI invariants:
    /// - `SettingsSection::ALL` retains exact 8 sections & `settings_nav_indicator_y` offsets;
    /// - `UsagePopoverKind::ContextFacts` is mutually exclusive & hidden on remote views;
    /// - Honest delivery status tooltips + `readonly_review` permission lock;
    /// - `SettingsSnapshot` & `filter_core_event_for_settings` propagate delegation routes & project context.
    #[test]
    fn wo160_t16_ui_three_entries_wo_003_font_floor_nav_offsets_and_honest_badges() {
        use crate::settings::{
            SettingsEvent, SettingsSection, SettingsSnapshot, filter_core_event_for_settings,
            settings_nav_indicator_y,
        };
        use workbench_core::command::CoreEvent;
        use workbench_core::context::{
            DelegationReviewMode, DelegationRouteSpec, GlobalDelegationRoutes,
        };
        use workbench_core::model::ThinkingLevel;

        // 1. Settings navigation rail preserves exact 8 sections & offsets (no extra top-level nav item).
        assert_eq!(SettingsSection::ALL.len(), 8);
        assert_eq!(settings_nav_indicator_y(SettingsSection::Appearance), 30.0);
        assert_eq!(settings_nav_indicator_y(SettingsSection::Engines), 66.0);
        assert_eq!(settings_nav_indicator_y(SettingsSection::Workspaces), 178.0);
        assert_eq!(settings_nav_indicator_y(SettingsSection::Monitor), 362.0);

        // 2. `UsagePopoverKind::ContextFacts` toggles on local threads and is hidden on remote views.
        let opened = next_menu_after_usage_trigger_with_long_session(
            None,
            UsagePopoverKind::ContextFacts,
            false,
            true,
        );
        assert_eq!(
            opened,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::ContextFacts))
        );
        assert_eq!(
            resolve_active_usage_popover_with_long_session(opened, false, true),
            Some(UsagePopoverKind::ContextFacts)
        );
        // Remote view (`supports_long_session == false`) hides ContextFacts cleanly.
        assert_eq!(
            next_menu_after_usage_trigger_with_long_session(
                None,
                UsagePopoverKind::ContextFacts,
                false,
                false,
            ),
            None
        );
        assert_eq!(
            resolve_active_usage_popover_with_long_session(opened, false, false),
            None
        );
        assert_eq!(
            usage_popover_title_for_harness(UsagePopoverKind::ContextFacts, HarnessKind::Codex),
            "固定事实与本轮上下文"
        );

        // 3. Capsule label, honest tooltips, and `readonly_review` lock detection.
        let mut insp = ThreadContextInspectorSnapshot::default();
        insp.thread_id = "thr-ro-1".into();
        insp.compaction_generation = 3;
        insp.capability_profile = CapabilityProfile::ReadOnlyReview;
        insp.delivery_status = ContextDeliveryStatus::Synced;
        let state = ComposerContextFactsState {
            thread_id: Some("thr-ro-1".into()),
            inspector: insp,
            active_tab: ContextFactsPopoverTab::PinnedFacts,
        };
        assert!(state.is_visible(false));
        assert!(!state.is_visible(true));
        assert!(state.is_readonly_review_locked(false));
        assert!(!state.is_readonly_review_locked(true));
        assert_eq!(state.capsule_label(), "固定事实 0 · 第 3 代");
        let synced_tip = honest_delivery_status_tooltip(ContextDeliveryStatus::Synced);
        assert!(synced_tip.contains("可靠投递回执"));
        assert!(synced_tip.contains("不保证模型主观遵守"));

        // 4. SettingsSnapshot & filter_core_event_for_settings propagate GlobalDelegationRoutes.
        let store = workbench_core::model::WorkbenchStore::empty_for_persistence();
        let routes = GlobalDelegationRoutes {
            execute: DelegationRouteSpec {
                harness: Some(HarnessKind::Pi),
                model_id: Some("pi-fast".into()),
                thinking_level: Some(ThinkingLevel::High),
            },
            review_mode: DelegationReviewMode::IndependentReadOnly,
            review: DelegationRouteSpec {
                harness: Some(HarnessKind::Codex),
                model_id: Some("gpt-5.4-review".into()),
                thinking_level: Some(ThinkingLevel::Max),
            },
            require_distinct_review_model: true,
        };
        let ev = CoreEvent::GlobalDelegationRoutesUpdated(routes.clone());
        let forwarded = filter_core_event_for_settings(&ev, &store, ThemeMode::Dark)
            .expect("GlobalDelegationRoutesUpdated must forward to SettingsWindow");
        assert!(matches!(forwarded, SettingsEvent::GlobalDelegationRoutesUpdated(_)));
        let mut snap = SettingsSnapshot::from_theme(ThemeMode::Dark);
        let apply = snap.apply_event(forwarded);
        assert!(apply.changed);
        assert_eq!(snap.global_delegation_routes, routes);
    }

    #[test]
    fn wo176_capsule_copy_fixed_fact_and_inline_edit_controls() {
        use crate::thread::context_proposals::ArchivedFactEditState;
        use workbench_core::context::{
            ContextProposal, ContextProposalPayload, ContextProposalStatus, FactStatus, PinnedFact,
        };

        let make_fact = |id: &str,
                         scope: FactScopeKind,
                         topic: Option<&str>,
                         rev: i64,
                         seq: i64,
                         kind: FactKind,
                         content: &str| PinnedFact {
            fact_id: id.into(),
            scope_kind: scope,
            thread_id: (scope == FactScopeKind::Thread).then(|| "thr-wo176".into()),
            project_id: (scope == FactScopeKind::Project).then(|| "ws-wo176".into()),
            topic_key: topic.map(str::to_string),
            content_seq: seq,
            revision: rev,
            fact_kind: kind,
            content: content.into(),
            byte_len: content.len(),
            source_item_id: None,
            source_item_seq: None,
            status: FactStatus::Active,
            superseded_by_fact_id: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_000_000 + rev,
        };

        let sel_fact = make_fact(
            "fact-sel-1",
            FactScopeKind::Thread,
            None,
            1,
            10,
            FactKind::UserVerbatim,
            "选区摘录：端口固定 8443",
        );
        let legacy_fact = make_fact(
            "fact-legacy-1",
            FactScopeKind::Thread,
            None,
            1,
            0,
            FactKind::TaskConstraint,
            "旧版无 topic_key 固定事实",
        );
        let topic_project_fact = make_fact(
            "fact-proj-1",
            FactScopeKind::Project,
            Some("deploy.region"),
            2,
            25,
            FactKind::TaskConstraint,
            "仅发布至 ap-southeast-1",
        );

        // 1. Capsule copy uses「固定事实」both without and with pending proposals.
        let mut insp_two = ThreadContextInspectorSnapshot::default();
        insp_two.thread_id = "thr-wo176".into();
        insp_two.compaction_generation = 3;
        insp_two.active_facts = vec![sel_fact.clone(), topic_project_fact.clone()];
        let state_two = ComposerContextFactsState {
            thread_id: Some("thr-wo176".into()),
            inspector: insp_two,
            active_tab: ContextFactsPopoverTab::PinnedFacts,
        };
        assert_eq!(state_two.capsule_label(), "固定事实 2 · 第 3 代");

        let mut insp_pending = ThreadContextInspectorSnapshot::default();
        insp_pending.thread_id = "thr-wo176".into();
        insp_pending.compaction_generation = 0;
        insp_pending.active_facts = vec![sel_fact.clone()];
        insp_pending.pending_proposals = vec![ContextProposal {
            proposal_id: "cp-wo176-1".into(),
            thread_id: "thr-wo176".into(),
            project_id: "ws-wo176".into(),
            proposal_seq: 1,
            source_item_id: None,
            source_item_seq: None,
            payload: ContextProposalPayload::Fact {
                topic_key: "db.port".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "PostgreSQL 端口 5439".into(),
                suggested_scope: FactScopeKind::Thread,
            },
            status: ContextProposalStatus::Pending,
            created_at_ms: 1_700_000_000_100,
        }];
        let state_pending = ComposerContextFactsState {
            thread_id: Some("thr-wo176".into()),
            inspector: insp_pending,
            active_tab: ContextFactsPopoverTab::PinnedFacts,
        };
        assert_eq!(state_pending.capsule_label(), "固定事实 1 · 待审 1 · 第 0 代");

        // 2. Popover title and honest tooltips use「固定事实」with zero legacy wording.
        let forbidden_legacy = concat!("必", "留");
        assert_eq!(
            usage_popover_title_for_harness(UsagePopoverKind::ContextFacts, HarnessKind::Codex),
            "固定事实与本轮上下文"
        );
        for status in [ContextDeliveryStatus::Synced, ContextDeliveryStatus::Pending] {
            let tip = honest_delivery_status_tooltip(status);
            assert!(tip.contains("固定事实"), "missing 固定事实 in tooltip: {tip}");
            assert!(!tip.contains(forbidden_legacy));
        }

        // 3. Inline edit state initializes cleanly for selection-pinned, legacy, and topic-keyed facts.
        for (fact, expect_topic) in [
            (&sel_fact, ""),
            (&legacy_fact, ""),
            (&topic_project_fact, "deploy.region"),
        ] {
            let edit = ArchivedFactEditState::from_fact(fact);
            assert_eq!(edit.fact_id, fact.fact_id);
            assert_eq!(edit.expected_revision, fact.revision);
            assert_eq!(edit.topic_key, expect_topic);
            assert_eq!(edit.content, fact.content);
        }

        // 4. Both bottom popover and workspace settings expose visible「编辑」buttons with zero legacy wording.
        let usage_raw = include_str!("usage_bar.rs").replace("\r\n", "\n");
        let usage_prod = usage_raw
            .split("#[cfg(test)]\nmod ")
            .next()
            .expect("usage_bar prod");
        assert!(usage_prod.contains("btn-edit-fact-"));
        assert!(usage_prod.contains(".child(\"编辑\")"));
        assert!(usage_prod.contains("固定事实与本轮上下文"));
        assert!(!usage_prod.contains(forbidden_legacy));

        let workspaces_raw = include_str!("../settings/pages/workspaces.rs").replace("\r\n", "\n");
        let workspaces_prod = workspaces_raw
            .split("#[cfg(test)]\nmod ")
            .next()
            .expect("workspaces prod");
        assert!(workspaces_prod.contains("settings-ws-fact-btn-edit-"));
        assert!(workspaces_prod.contains(".child(\"编辑\")"));
        assert!(workspaces_prod.contains("项目固定事实"));
        assert!(workspaces_prod.contains("新增项目固定事实"));
        assert!(!workspaces_prod.contains(forbidden_legacy));
    }

    #[test]
    fn wo191_quota_external_window_projection_5h_7d_and_graceful_fallback() {
        let now_ms = 1_798_000_000_000_i64;
        let future_5h = Some("2099-12-26T10:00:00Z".to_string());
        let future_7d = Some("2099-12-31T10:00:00Z".to_string());

        // 1. Agy with both 5h and 7d buckets: switching 5h <-> 7d immediately switches pill data.
        let agy_dual = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            agy_quota: Some(AgyQuotaSnapshot {
                fetched_at_ms: now_ms,
                description: None,
                source: "agy".into(),
                buckets: vec![
                    QuotaBucket {
                        id: "gemini-5h".into(),
                        group_name: Some("Gemini Models".into()),
                        group_order: 0,
                        window: "5h".into(),
                        period: QuotaPeriodKind::FiveHour,
                        remaining_permille: 680,
                        used_percent: 32,
                        remaining_percent: 68,
                        reset_time: future_5h.clone(),
                        description: None,
                    },
                    QuotaBucket {
                        id: "gemini-weekly".into(),
                        group_name: Some("Gemini Models".into()),
                        group_order: 0,
                        window: "weekly".into(),
                        period: QuotaPeriodKind::Weekly,
                        remaining_permille: 910,
                        used_percent: 9,
                        remaining_percent: 91,
                        reset_time: future_7d.clone(),
                        description: None,
                    },
                ],
            }),
            ..Default::default()
        };

        let s_5h = build_usage_strip_summary_at_for_window(
            &agy_dual,
            None,
            QuotaExternalWindow::FiveHour,
            now_ms,
        );
        assert_eq!(s_5h.quota_item.as_ref().unwrap().text, "额度 68% (5h)");
        assert_eq!(s_5h.quota_remaining_permille, Some(680));

        let s_7d = build_usage_strip_summary_at_for_window(
            &agy_dual,
            None,
            QuotaExternalWindow::SevenDay,
            now_ms,
        );
        assert_eq!(s_7d.quota_item.as_ref().unwrap().text, "额度 91% (7d)");
        assert_eq!(s_7d.quota_remaining_permille, Some(910));

        // 2. Agy with ONLY 5h bucket when 7d is selected: gracefully falls back & annotates.
        let agy_5h_only = ComposerUsageMetricsState {
            harness: HarnessKind::Agy,
            model_id: Some("gemini-4-neon-high".into()),
            agy_quota: Some(AgyQuotaSnapshot {
                fetched_at_ms: now_ms,
                description: None,
                source: "agy".into(),
                buckets: vec![QuotaBucket {
                    id: "gemini-5h".into(),
                    group_name: Some("Gemini Models".into()),
                    group_order: 0,
                    window: "5h".into(),
                    period: QuotaPeriodKind::FiveHour,
                    remaining_permille: 640,
                    used_percent: 36,
                    remaining_percent: 64,
                    reset_time: future_5h,
                    description: None,
                }],
            }),
            ..Default::default()
        };
        let fallback_agy = build_usage_strip_summary_at_for_window(
            &agy_5h_only,
            None,
            QuotaExternalWindow::SevenDay,
            now_ms,
        );
        assert_eq!(fallback_agy.quota_item.as_ref().unwrap().text, "额度 64% (5h·无7d)");
        assert_eq!(fallback_agy.quota_remaining_permille, Some(640));
        assert!(
            fallback_agy
                .quota_tooltip_text
                .as_deref()
                .unwrap()
                .contains("已优雅回退")
        );

        // 3. Codex with 5h primary & 7d secondary: switches cleanly and handles 5h-only fallback.
        let codex_state = ComposerUsageMetricsState {
            harness: HarnessKind::Codex,
            ..Default::default()
        };
        let codex_dual = CodexRateLimitsSnapshot {
            limit_id: Some("codex".into()),
            plan_type: Some("pro".into()),
            rate_limit_reached_type: None,
            primary: Some(CodexRateLimitWindow {
                used_percent: Some(64),
                resets_at: Some((now_ms + 3_600_000) / 1000),
                window_duration_mins: Some(300),
            }),
            secondary: Some(CodexRateLimitWindow {
                used_percent: Some(22),
                resets_at: Some((now_ms + 86_400_000) / 1000),
                window_duration_mins: Some(10_080),
            }),
        };
        let c_5h = build_usage_strip_summary_at_for_window(
            &codex_state,
            Some(&codex_dual),
            QuotaExternalWindow::FiveHour,
            now_ms,
        );
        assert_eq!(c_5h.quota_item.as_ref().unwrap().text, "额度 36% (5h)");
        assert_eq!(c_5h.quota_remaining_permille, Some(360));

        let c_7d = build_usage_strip_summary_at_for_window(
            &codex_state,
            Some(&codex_dual),
            QuotaExternalWindow::SevenDay,
            now_ms,
        );
        assert_eq!(c_7d.quota_item.as_ref().unwrap().text, "额度 78% (7d)");
        assert_eq!(c_7d.quota_remaining_permille, Some(780));

        let codex_5h_only = CodexRateLimitsSnapshot {
            secondary: None,
            ..codex_dual
        };
        let c_fb = build_usage_strip_summary_at_for_window(
            &codex_state,
            Some(&codex_5h_only),
            QuotaExternalWindow::SevenDay,
            now_ms,
        );
        assert_eq!(c_fb.quota_item.as_ref().unwrap().text, "额度 36% (5h·无7d)");
        assert_eq!(c_fb.quota_remaining_permille, Some(360));

        // 4. Static wiring guard for popover 5h/7d toggle & WO-191 Canvas renderer.
        let raw = include_str!("usage_bar.rs");
        let prod = raw.split("#[cfg(test)]").next().expect("prod section");
        assert!(prod.contains("btn-quota-ext-window-5h"));
        assert!(prod.contains("btn-quota-ext-window-7d"));
        assert!(prod.contains("paint_wo191_quota_particles("));
        assert!(prod.contains("set_quota_external_window("));
    }

    #[test]
    fn wo192_thread_timers_badge_visibility_formatting_and_cancel_state_machine() {
        use workbench_core::model::{
            SubmitOrigin, ThreadRunState, TranscriptItem, WorkbenchStore,
        };
        use workbench_core::store::{ThreadTimerRecord, ThreadTimerState};

        // 2026-12-31T14:30:00+08:00 == 2026-12-31T06:30:00Z
        let fire_1430_ms = workbench_core::store::parse_wake_at_to_epoch_ms(
            "2026-12-31T14:30:00+08:00",
            0,
            480,
        )
        .unwrap();
        let fire_1545_ms = fire_1430_ms + 75 * 60_000;

        let mk_timer = |id: &str, fire_at_ms: i64, state: ThreadTimerState| ThreadTimerRecord {
            id: id.into(),
            thread_id: "thr-1".into(),
            request_id: None,
            message: format!("任务 {id}"),
            next_fire_at_ms: fire_at_ms,
            state,
            retry_count: 0,
            retry_after_ms: None,
            last_error: None,
            created_at_ms: fire_at_ms - 60_000,
            updated_at_ms: fire_at_ms - 60_000,
        };

        // 1. Empty / remote / terminal-only states stay completely hidden (0px placeholder).
        let empty_state = ComposerThreadTimersState {
            thread_id: Some("thr-1".into()),
            timers: Vec::new(),
        };
        assert!(!empty_state.is_visible(false));
        assert_eq!(empty_state.badge_label_with_offset(Some(480)), None);

        let terminal_only = ComposerThreadTimersState {
            thread_id: Some("thr-1".into()),
            timers: vec![
                mk_timer("t-done", fire_1430_ms, ThreadTimerState::Delivered),
                mk_timer("t-cancel", fire_1545_ms, ThreadTimerState::Cancelled),
            ],
        };
        assert!(!terminal_only.is_visible(false));

        // 2. Active armed / pending_delivery timers format as `定时唤醒 N · HH:MM` (earliest first).
        let one_active = ComposerThreadTimersState {
            thread_id: Some("thr-1".into()),
            timers: vec![mk_timer("t-1", fire_1430_ms, ThreadTimerState::Armed)],
        };
        assert!(one_active.is_visible(false));
        assert!(!one_active.is_visible(true), "remote sessions must hide local timer badge");
        assert_eq!(
            one_active.badge_label_with_offset(Some(480)).as_deref(),
            Some("定时唤醒 1 · 14:30")
        );

        let two_active = ComposerThreadTimersState {
            thread_id: Some("thr-1".into()),
            timers: vec![
                mk_timer("t-late", fire_1545_ms, ThreadTimerState::PendingDelivery),
                mk_timer("t-early", fire_1430_ms, ThreadTimerState::Armed),
                mk_timer("t-done", fire_1430_ms - 60_000, ThreadTimerState::Delivered),
            ],
        };
        assert_eq!(
            two_active.badge_label_with_offset(Some(480)).as_deref(),
            Some("定时唤醒 2 · 14:30")
        );

        // 3. Popover toggle & auto-close state machine when last timer is cancelled.
        let opened = next_menu_after_usage_trigger_with_timers(
            None,
            UsagePopoverKind::ThreadTimers,
            false,
            true,
            true,
        );
        assert_eq!(
            opened,
            Some(ComposerPopupMenu::Usage(UsagePopoverKind::ThreadTimers))
        );
        assert_eq!(
            resolve_active_usage_popover_with_timers(opened, false, true, true),
            Some(UsagePopoverKind::ThreadTimers)
        );
        // Once last timer is cancelled (has_active_timers = false), popover auto-suppresses.
        assert_eq!(
            resolve_active_usage_popover_with_timers(opened, false, true, false),
            None
        );
        assert_eq!(
            next_menu_after_usage_trigger_with_timers(
                None,
                UsagePopoverKind::ThreadTimers,
                false,
                true,
                false,
            ),
            None
        );
        // Clicking badge again toggles closed.
        assert_eq!(
            next_menu_after_usage_trigger_with_timers(
                opened,
                UsagePopoverKind::ThreadTimers,
                false,
                true,
                true,
            ),
            None
        );

        // 4. WorkbenchStore preserves user draft & active thread on TimerWake and keeps Idle state
        //    untouched when timers update.
        let mut store = WorkbenchStore::with_demo_data();
        let active_id = store.active_thread_id.clone().expect("active thread");
        let initial_state = store
            .threads
            .iter()
            .find(|t| t.id == active_id)
            .expect("active thread summary")
            .state
            .clone();
        store.set_draft_text(Some(&active_id), "用户正在输入的草稿".into());
        let mut armed_timer = mk_timer("t-1", fire_1430_ms, ThreadTimerState::Armed);
        armed_timer.thread_id = active_id.clone();
        store.apply_thread_timers_updated(active_id.clone(), vec![armed_timer]);
        assert_eq!(store.active_timers_for(&active_id).len(), 1);
        assert_eq!(
            store
                .threads
                .iter()
                .find(|t| t.id == active_id)
                .unwrap()
                .state,
            initial_state,
            "registering/updating wake timers must never alter ThreadRunState"
        );

        let wake_origin = SubmitOrigin::TimerWake {
            timer_ids: vec!["t-1".into()],
        };
        let mut wake_thread = store
            .threads
            .iter()
            .find(|t| t.id == active_id)
            .unwrap()
            .clone();
        wake_thread.state = ThreadRunState::Running {
            action_summary: "处理定时唤醒".into(),
        };
        let outcome = store.apply_prompt_submitted(
            wake_thread,
            workbench_core::model::SequencedTranscriptItem {
                item_seq: 5,
                item: TranscriptItem::user(
                    "wake-1",
                    "[workbench timer wake] Scheduled wake timer(s) fired for this thread:\n- timer_id=t-1",
                    "刚刚",
                ),
            },
            false,
            &wake_origin,
        );
        assert!(!outcome.cleared_matching_draft);
        assert_eq!(
            store.draft_for(Some(&active_id)),
            "用户正在输入的草稿",
            "TimerWake must never clear the user's draft"
        );

        // Static wiring check: badge & cancel button exist in production render paths.
        let raw = include_str!("usage_bar.rs");
        let prod = raw.split("#[cfg(test)]").next().expect("prod section");
        assert!(prod.contains("btn-composer-usage-thread-timers"));
        assert!(prod.contains("composer-usage-thread-timers-popover"));
        assert!(prod.contains("btn-cancel-thread-timer"));
        assert!(prod.contains("this.cancel_thread_timer("));
    }
}
