//! Curated Endfield-inspired finite precision motion primitives (`V4-10`..`V4-13`).
//!
//! All animations obey four hard invariants:
//! 1. Finite bounded duration (<= 360ms / 140ms / 180-220ms critically-damped / 180ms / 200ms).
//! 2. Immediately interruptible and released upon completion (zero idle repaint loops).
//! 3. `cx.reduce_motion() == true` settles every channel in 0ms without requesting frames.
//! 4. Strictly built atop `gpui-base 0.13.0` `motion` (`Spring`, `Easing::cubic_bezier`, `animate_keyframes`).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gpui::{App, SharedString, Window};
use gpui_base::animation::ease_out_cubic;
use gpui_base::motion::{
    Easing, Keyframe, Keyframes, Spring, Timing, TransitionId, animate_keyframes,
};
use workbench_core::theme::ThemeMode;

/// `V4-10`: Cold-start empty-state precision ignition total duration (320-360ms, <= 360ms).
pub const COLD_START_IGNITION_DURATION: Duration = Duration::from_millis(350);
/// `V4-11`: Send & Approve primary button bottom-edge sweep duration (exact 140ms).
pub const CORE_BUTTON_SWEEP_DURATION: Duration = Duration::from_millis(140);
/// `V4-12`: Critically-damped spring response for 3-tab inspector & 6-page settings nav (180-220ms).
pub const CRITICALLY_DAMPED_SPRING_RESPONSE: Duration = Duration::from_millis(200);
/// `V4-12`: Dropdowns & popovers pulse ease-out duration (90-120ms).
pub const POPOVER_PULSE_DURATION: Duration = Duration::from_millis(105);
/// `V4-13`: Composer top-edge 1px electric-cyan turn-start sweep duration (exact 180ms).
pub const TURN_START_SWEEP_DURATION: Duration = Duration::from_millis(180);
/// `V4-13`: Settings Peers host/relay lock confirmation feedback duration (exact 200ms).
pub const PEER_LOCK_FEEDBACK_DURATION: Duration = Duration::from_millis(200);

/// Fixed width (DIP) shared by inline Approval primary confirm buttons (`V4-11`).
pub const APPROVAL_PRIMARY_BTN_WIDTH: f32 = 82.0;

/// Process-lifetime guard ensuring cold-start precision ignition (`V4-10`) runs at most once per
/// `App` launch and never replays when reopening the main window from the Windows system tray.
#[derive(Debug, Clone, Copy, Default)]
pub struct ColdStartIgnitionClaimed;

impl gpui::Global for ColdStartIgnitionClaimed {}

/// Returns the `gpui-base 0.13.0` critically-damped `Spring` (`response = 200ms`, `damping = 1.0`)
/// guaranteeing zero overshoot and velocity-preserving mid-flight retargeting (`V4-12`).
pub const fn critically_damped_spring(epsilon: f32) -> Spring {
    Spring::new(CRITICALLY_DAMPED_SPRING_RESPONSE)
        .with_damping(1.0)
        .with_epsilon(epsilon)
}

/// Returns `cubic_bezier(0.05, 0.95, 0.15, 1.00)` for 90-120ms popover pulse ease-out (`V4-12`).
pub fn popover_pulse_easing() -> Easing {
    Easing::cubic_bezier(0.05, 0.95, 0.15, 1.00).expect("valid popover pulse cubic bezier")
}

/// Samples a one-shot 105ms pulse ease-out (`0.0 -> 1.0`) via `gpui_base::motion::animate_keyframes`.
///
/// Immediately returns `1.0` without scheduling animation frames when `cx.reduce_motion()` is `true`,
/// and stops requesting frames as soon as 105ms elapses.
pub fn sample_popover_pulse(
    channel: &'static str,
    generation: u64,
    window: &mut Window,
    cx: &mut App,
) -> f32 {
    let id = TransitionId::from((
        SharedString::from(channel),
        SharedString::from(generation.to_string()),
    ));
    let keyframes = Keyframes::try_new([Keyframe::new(0.0, 0.0_f32), Keyframe::new(1.0, 1.0_f32)])
        .expect("valid popover pulse keyframes");
    let timing = Timing::new(POPOVER_PULSE_DURATION).ease(popover_pulse_easing());
    animate_keyframes(id, &keyframes, timing, window, cx)
        .value
        .clamp(0.0, 1.0)
}

fn sub_progress(elapsed: Duration, start_ms: u64, end_ms: u64) -> f32 {
    let e_ms = elapsed.as_secs_f32() * 1000.0;
    let s = start_ms as f32;
    let e = end_ms as f32;
    if e <= s {
        return if e_ms >= s { 1.0 } else { 0.0 };
    }
    let raw = ((e_ms - s) / (e - s)).clamp(0.0, 1.0);
    ease_out_cubic(raw)
}

/// Sampled 3-beat channels for the cold-start empty-state precision ignition (`V4-10`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IgnitionSample {
    pub active: bool,
    /// `0..=1`: `✧` brand emblem hairline bracket expansion (0..130ms).
    pub emblem_expand: f32,
    /// `0..=1`: 「哆啦A梦的四次元口袋」 title horizontal Block Wipe reveal (80..230ms).
    pub title_wipe: f32,
    /// `0..=1`: empty-state composer top-edge 1px Trim Path sweep (170..350ms).
    pub dock_trim: f32,
}

impl IgnitionSample {
    pub const SETTLED: Self = Self {
        active: false,
        emblem_expand: 1.0,
        title_wipe: 1.0,
        dock_trim: 1.0,
    };
}

/// One-shot finite state machine for cold-start empty-state precision ignition (`V4-10`, <= 360ms).
///
/// Consumed permanently once completed, interrupted (typing, clicking, switching thread, opening
/// overlays), or skipped (`reduce_motion == true`, tray reopen, or non-empty initial thread).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdStartIgnitionState {
    Active { started_at: Instant },
    Consumed,
}

impl ColdStartIgnitionState {
    pub fn new(should_ignite: bool, reduce_motion: bool, now: Instant) -> Self {
        if should_ignite && !reduce_motion {
            Self::Active { started_at: now }
        } else {
            Self::Consumed
        }
    }

    #[cfg(test)]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    /// Immediately settles and consumes ignition (called on typing, clicks, thread switch, etc.).
    /// Returns `true` if ignition was actively playing and just got interrupted.
    pub fn interrupt(&mut self) -> bool {
        if matches!(self, Self::Active { .. }) {
            *self = Self::Consumed;
            true
        } else {
            false
        }
    }

    pub fn sample(&mut self, now: Instant, reduce_motion: bool) -> IgnitionSample {
        let Self::Active { started_at } = *self else {
            return IgnitionSample::SETTLED;
        };
        if reduce_motion {
            *self = Self::Consumed;
            return IgnitionSample::SETTLED;
        }
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= COLD_START_IGNITION_DURATION {
            *self = Self::Consumed;
            return IgnitionSample::SETTLED;
        }
        IgnitionSample {
            active: true,
            emblem_expand: sub_progress(elapsed, 0, 130),
            title_wipe: sub_progress(elapsed, 80, 230),
            dock_trim: sub_progress(elapsed, 170, 350),
        }
    }
}

/// Finite 140ms one-shot bottom-edge sweep state for Send & Approve buttons (`V4-11`).
///
/// Releases its active slot immediately after 140ms so idle frames stay at 0.
#[derive(Debug, Clone, Default)]
pub struct BottomEdgeSweepState {
    active: Option<(String, Instant)>,
}

impl BottomEdgeSweepState {
    pub const COMPOSER_SEND_KEY: &'static str = "composer-send";

    pub fn approve_key(card_id: &str) -> String {
        format!("approve::{card_id}")
    }

    pub fn trigger(&mut self, key: impl Into<String>, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        self.active = Some((key.into(), now));
        true
    }

    pub fn sample(&mut self, key: &str, now: Instant, reduce_motion: bool) -> Option<f32> {
        if reduce_motion {
            self.active = None;
            return None;
        }
        let (active_key, started_at) = self.active.as_ref()?;
        let elapsed = now.saturating_duration_since(*started_at);
        if elapsed >= CORE_BUTTON_SWEEP_DURATION {
            self.active = None;
            return None;
        }
        if active_key != key {
            return None;
        }
        let t = (elapsed.as_secs_f32() / CORE_BUTTON_SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some(ease_out_cubic(t))
    }

    /// Returns the active `(card_id, eased_progress)` if an approval sweep is currently running.
    pub fn sample_active_approval(
        &mut self,
        now: Instant,
        reduce_motion: bool,
    ) -> Option<(String, f32)> {
        if reduce_motion {
            self.active = None;
            return None;
        }
        let (active_key, started_at) = self.active.as_ref()?;
        let elapsed = now.saturating_duration_since(*started_at);
        if elapsed >= CORE_BUTTON_SWEEP_DURATION {
            self.active = None;
            return None;
        }
        let card_id = active_key.strip_prefix("approve::")?;
        let t = (elapsed.as_secs_f32() / CORE_BUTTON_SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some((card_id.to_string(), ease_out_cubic(t)))
    }

    pub fn is_active_at(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        if let Some((_, started_at)) = self.active
            && now.saturating_duration_since(started_at) >= CORE_BUTTON_SWEEP_DURATION
        {
            self.active = None;
        }
        self.active.is_some()
    }
}

/// Truthful foreground execution signal priority for the composer status strip (`V4-13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForegroundSignalState {
    #[default]
    Idle,
    Running,
    PendingAttention,
    Error,
}

/// One-shot 180ms electric-cyan top-edge sweep when a foreground turn genuinely starts (`V4-13`).
///
/// Immediately cancels if `reduce_motion` is enabled or the thread leaves `ForegroundSignalState::Running`
/// (e.g., entering `PendingAttention` turns amber right away with zero residual cyan sweep).
#[derive(Debug, Clone, Default)]
pub struct TurnStartSweepState {
    active: Option<(String, Instant)>,
}

impl TurnStartSweepState {
    pub fn trigger(
        &mut self,
        thread_id: impl Into<String>,
        now: Instant,
        reduce_motion: bool,
    ) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        self.active = Some((thread_id.into(), now));
        true
    }

    /// Transfers an active sweep from an optimistic placeholder thread ID to its committed ID.
    pub fn rekey(&mut self, old_thread_id: &str, new_thread_id: impl Into<String>) {
        if let Some((ref mut tid, _)) = self.active
            && tid == old_thread_id
        {
            *tid = new_thread_id.into();
        }
    }

    pub fn sample(
        &mut self,
        thread_id: &str,
        signal: ForegroundSignalState,
        now: Instant,
        reduce_motion: bool,
    ) -> Option<f32> {
        if reduce_motion {
            self.active = None;
            return None;
        }
        let (active_tid, started_at) = self.active.as_ref()?;
        if active_tid != thread_id {
            return None;
        }
        if signal != ForegroundSignalState::Running {
            self.active = None;
            return None;
        }
        let elapsed = now.saturating_duration_since(*started_at);
        if elapsed >= TURN_START_SWEEP_DURATION {
            self.active = None;
            return None;
        }
        let t = (elapsed.as_secs_f32() / TURN_START_SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some(ease_out_cubic(t))
    }

    pub fn is_active_at(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        if let Some((_, started_at)) = self.active
            && now.saturating_duration_since(started_at) >= TURN_START_SWEEP_DURATION
        {
            self.active = None;
        }
        self.active.is_some()
    }
}

/// One-shot 200ms lock confirmation state for Settings `Peers` host & relay badges (`V4-13`).
#[derive(Debug, Clone, Default)]
pub struct PeerLockFeedbackState {
    active: BTreeMap<String, Instant>,
}

impl PeerLockFeedbackState {
    pub const RELAY_KEY: &'static str = "__relay__";

    pub fn trigger(&mut self, key: impl Into<String>, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active.clear();
            return false;
        }
        self.active.insert(key.into(), now);
        true
    }

    pub fn sample(&mut self, key: &str, now: Instant, reduce_motion: bool) -> Option<f32> {
        if reduce_motion {
            self.active.clear();
            return None;
        }
        let started_at = self.active.get(key).copied()?;
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= PEER_LOCK_FEEDBACK_DURATION {
            self.active.remove(key);
            return None;
        }
        let t =
            (elapsed.as_secs_f32() / PEER_LOCK_FEEDBACK_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some(ease_out_cubic(t))
    }

    pub fn prune_and_is_active(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active.clear();
            return false;
        }
        self.active
            .retain(|_, started_at| now.saturating_duration_since(*started_at) < PEER_LOCK_FEEDBACK_DURATION);
        !self.active.is_empty()
    }
}

/// Per-render snapshot synced by `WorkbenchShell::render` for `composer/`, `cards/`, and `thread/`
/// so child renderers stay stateless and zero-allocation (`V4-10`, `V4-11`, `V4-12`, `V4-13`).
#[derive(Debug, Clone, Default)]
pub struct ShellMotionSnapshot {
    pub ignition_active: bool,
    pub ignition_emblem_expand: f32,
    pub ignition_title_wipe: f32,
    pub ignition_dock_trim: f32,
    pub send_button_sweep: Option<f32>,
    pub approve_card_sweep: Option<(String, f32)>,
    pub turn_start_sweep: Option<f32>,
    pub foreground_signal: ForegroundSignalState,
    pub composer_menu_gen: u64,
    pub slash_menu_gen: u64,
    pub mention_menu_gen: u64,
    pub workspace_quick_menu_gen: u64,
    pub header_more_menu_gen: u64,
    pub palette_open_gen: u64,
}

impl gpui::Global for ShellMotionSnapshot {}

// ============================================================================
// WO-191: Quota Welding Sparks Dissolve & Particle Reassemble Physics Engine
// 1:1 Rust/GPUI port of `docs/wo191-quota-particles-demo.html`
// ============================================================================

/// Minimum absolute percentage delta (`>= 5.0%`) required between the persisted last-opened
/// quota snapshot and the live quota percentage to trigger a particle animation (`WO-191`).
pub const QUOTA_ANIMATION_DELTA_THRESHOLD_PCT: f32 = 5.0;

/// Specular sweep highlight duration (seconds) triggered as reassembling particles lock in.
pub const QUOTA_REASSEMBLE_SPECULAR_SECS: f32 = 0.62;
/// Lock-in crystallization micro-spark tail duration (seconds) after particle arrival.
pub const QUOTA_REASSEMBLE_LOCK_IN_SECS: f32 = 0.11;
/// Left canvas bleed offset (DIP) relative to the progress bar track start.
pub const QUOTA_CANVAS_PAD_LEFT: f32 = 14.0;
/// Top canvas bleed offset (DIP) above the progress bar track top edge.
pub const QUOTA_CANVAS_PAD_TOP: f32 = 28.0;
/// Right canvas bleed allowance (DIP) beyond the progress bar track end.
pub const QUOTA_CANVAS_PAD_RIGHT: f32 = 22.0;
/// Total virtual canvas height (DIP) spanning upward jet headroom and card-bottom bounce floor.
pub const QUOTA_CANVAS_HEIGHT: f32 = 68.0;
/// Vertical offset below the bar track bottom edge where sparks bounce off the virtual card floor.
pub const QUOTA_CARD_FLOOR_OFFSET_Y: f32 = 24.0;

/// Three-state animation verdict for a quota bar comparing `last_opened_pct` vs `current_pct` (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuotaTransitionKind {
    /// `|current_pct - last_opened_pct| < 5.0` — silent static update, zero particle overhead.
    #[default]
    None,
    /// `current_pct <= last_opened_pct - 5.0` — high-precision welding sparks dissolve.
    Dissolve,
    /// `current_pct >= last_opened_pct + 5.0` — luminous arc-converging particle reassemble.
    Reassemble,
}

/// Evaluates the `>= 5.0%` delta threshold between `last_opened_pct` and `current_pct` (`WO-191`).
///
/// Includes a `1e-4` float-rounding tolerance so exact `±5.0%` boundaries (including tenths of a
/// percent such as `72.3% -> 67.3%`) classify cleanly.
pub fn classify_quota_transition(last_opened_pct: f32, current_pct: f32) -> QuotaTransitionKind {
    if !last_opened_pct.is_finite() || !current_pct.is_finite() {
        return QuotaTransitionKind::None;
    }
    let prev = last_opened_pct.clamp(0.0, 100.0);
    let curr = current_pct.clamp(0.0, 100.0);
    let delta = curr - prev;
    const EPS: f32 = 1e-4;
    if delta <= -(QUOTA_ANIMATION_DELTA_THRESHOLD_PCT - EPS) {
        QuotaTransitionKind::Dissolve
    } else if delta >= (QUOTA_ANIMATION_DELTA_THRESHOLD_PCT - EPS) {
        QuotaTransitionKind::Reassemble
    } else {
        QuotaTransitionKind::None
    }
}

/// Resolves the baseline percentage for a quota key when no persisted snapshot exists yet (`100.0%`).
pub fn resolve_quota_baseline_pct(last_opened_pct: Option<f32>) -> f32 {
    last_opened_pct
        .filter(|v| v.is_finite())
        .map_or(100.0, |v| v.clamp(0.0, 100.0))
}

/// Deterministic Mulberry32 PRNG matching `wo191-quota-particles-demo.html`.
#[derive(Debug, Clone, Copy)]
struct Mulberry32 {
    state: u32,
}

impl Mulberry32 {
    fn new(seed: u32) -> Self {
        Self { state: seed }
    }

    fn next_f32(&mut self) -> f32 {
        self.state = self.state.wrapping_add(0x6d2b_79f5);
        let mut t = (self.state ^ (self.state >> 15)).wrapping_mul(1 | self.state);
        t = (t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t))) ^ t;
        ((t ^ (t >> 14)) as f32) / 4_294_967_296.0
    }
}

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn ease_out_quart(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u * u
}

#[inline]
fn ease_in_out_cubic(t: f32) -> f32 {
    let u = t.clamp(0.0, 1.0);
    if u < 0.5 {
        4.0 * u * u * u
    } else {
        1.0 - (-2.0 * u + 2.0).powi(3) / 2.0
    }
}

/// Linearly interpolates between two RGB color triplets.
#[inline]
pub fn lerp_rgb_u8(c1: [u8; 3], c2: [u8; 3], t: f32) -> [u8; 3] {
    let u = t.clamp(0.0, 1.0);
    [
        lerp_f32(f32::from(c1[0]), f32::from(c2[0]), u)
            .round()
            .clamp(0.0, 255.0) as u8,
        lerp_f32(f32::from(c1[1]), f32::from(c2[1]), u)
            .round()
            .clamp(0.0, 255.0) as u8,
        lerp_f32(f32::from(c1[2]), f32::from(c2[2]), u)
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

/// Converts an RGB triplet and opacity `[0, 1]` into GPUI [`gpui::Hsla`].
#[inline]
pub fn rgb_u8_to_hsla(rgb: [u8; 3], alpha: f32) -> gpui::Hsla {
    let hex = (u32::from(rgb[0]) << 16) | (u32::from(rgb[1]) << 8) | u32::from(rgb[2]);
    gpui::Hsla::from(gpui::rgb(hex)).opacity(alpha.clamp(0.0, 1.0))
}

/// Theme-adaptive color palette for welding sparks and reassemble particles (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaParticlePalette {
    pub is_light: bool,
    pub weld_white: [u8; 3],
    pub weld_gold: [u8; 3],
    pub weld_orange: [u8; 3],
    pub weld_red: [u8; 3],
    pub weld_rim: [u8; 3],
    pub arc_core: [u8; 3],
    pub arc_gold: [u8; 3],
    pub arc_halo: [u8; 3],
    pub reform_jade: [u8; 3],
    pub reform_jade_hi: [u8; 3],
    pub reform_amber: [u8; 3],
    pub reform_core: [u8; 3],
}

impl QuotaParticlePalette {
    pub const fn for_theme(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self {
                is_light: true,
                // High-contrast molten gold -> blazing orange -> deep crimson + copper rim on Porcelain
                weld_white: [255, 224, 118],
                weld_gold: [235, 134, 16],
                weld_orange: [217, 72, 15],
                weld_red: [168, 28, 18],
                weld_rim: [124, 34, 10],
                arc_core: [255, 253, 245], // #FFFDF5
                arc_gold: [245, 158, 11],
                arc_halo: [217, 70, 14],
                // Light reassemble: #186153 jade + #8C4A0E amber
                reform_jade: [24, 97, 83],
                reform_jade_hi: [48, 156, 135],
                reform_amber: [140, 74, 14],
                reform_core: [255, 250, 240],
            },
            ThemeMode::Dark => Self {
                is_light: false,
                // Authentic blackbody cooling: #FFFDF7 -> #FFD56A -> #FF8A2B -> #D94418
                weld_white: [255, 253, 247],
                weld_gold: [255, 213, 106],
                weld_orange: [255, 138, 43],
                weld_red: [217, 68, 24],
                weld_rim: [255, 138, 43],
                arc_core: [255, 253, 245], // #FFFDF5
                arc_gold: [255, 224, 130], // #FFE082
                arc_halo: [255, 124, 34],
                // Dark reassemble: #77CBB9 jade + #F2BB7C amber
                reform_jade: [119, 203, 185],
                reform_jade_hi: [184, 241, 229],
                reform_amber: [242, 187, 124],
                reform_core: [242, 255, 251],
            },
        }
    }

    /// Authentic blackbody thermal cooling ramp (`1.0` incandescent white -> gold -> orange -> `0.0` crimson).
    pub fn blackbody_color(&self, heat: f32) -> [u8; 3] {
        let h = heat.clamp(0.0, 1.0);
        if h > 0.76 {
            lerp_rgb_u8(self.weld_gold, self.weld_white, (h - 0.76) / 0.24)
        } else if h > 0.42 {
            lerp_rgb_u8(self.weld_orange, self.weld_gold, (h - 0.42) / 0.34)
        } else {
            lerp_rgb_u8(self.weld_red, self.weld_orange, h / 0.42)
        }
    }
}

/// Session-open delta readout retained while the quota popover remains open (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaBarOpenDelta {
    pub prev_pct: f32,
    pub current_pct: f32,
    pub kind: QuotaTransitionKind,
}

/// One primary high-velocity welding spark particle with gravity parabola & floor bounce (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaWeldingSpark {
    pub spawn_secs: f32,
    pub life_secs: f32,
    pub dead: bool,
    pub x: f32,
    pub y: f32,
    pub prev_x: f32,
    pub prev_y: f32,
    pub vx: f32,
    pub vy: f32,
    pub gravity: f32,
    pub drag: f32,
    pub width: f32,
    pub streak_factor: f32,
    pub floor_y: f32,
    pub restitution: f32,
    pub bounces: u8,
    pub max_bounces: u8,
    pub can_shatter: bool,
    pub heat_boost: f32,
    pub flicker_phase: f32,
}

/// One secondary micro-star shattered off the virtual card floor on impact (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaSubSpark {
    pub born_at_secs: f32,
    pub life_secs: f32,
    pub x: f32,
    pub y: f32,
    pub prev_x: f32,
    pub prev_y: f32,
    pub vx: f32,
    pub vy: f32,
    pub gravity: f32,
    pub drag: f32,
    pub width: f32,
    pub streak_factor: f32,
    pub floor_y: f32,
}

/// One arc-converging reassemble particle flying from right-side void into `[from_pct..to_pct]` (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaReassembleParticle {
    pub spawn_secs: f32,
    pub flight_secs: f32,
    pub arrival_secs: f32,
    pub sx: f32,
    pub sy: f32,
    pub cx: f32,
    pub cy: f32,
    pub tx: f32,
    pub ty: f32,
    pub size: f32,
    pub is_amber_accent: bool,
}

impl QuotaReassembleParticle {
    /// Evaluates quadratic Bézier position at normalized flight time `u in [0, 1]` using `easeOutQuart`.
    pub fn sample_bezier(&self, u: f32) -> (f32, f32) {
        let t = ease_out_quart(u);
        let inv = 1.0 - t;
        let x = inv * inv * self.sx + 2.0 * inv * t * self.cx + t * t * self.tx;
        let y = inv * inv * self.sy + 2.0 * inv * t * self.cy + t * t * self.ty;
        (x, y)
    }
}

/// Ready-to-paint velocity-stretched tapered needle spark (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaNeedleSparkRender {
    pub x: f32,
    pub y: f32,
    pub prev_x: f32,
    pub prev_y: f32,
    pub vx: f32,
    pub vy: f32,
    pub width: f32,
    pub streak_factor: f32,
    pub heat: f32,
    pub alpha: f32,
}

/// Ready-to-paint high-energy cutting electric arc at the retracting bar edge (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaCuttingArcRender {
    pub front_x: f32,
    pub bar_center_y: f32,
    pub jx: f32,
    pub jy: f32,
    pub intensity: f32,
    pub halo_r: f32,
    pub elapsed_ms: f32,
    pub track_h: f32,
}

/// Ready-to-paint converging reassemble mote or lock-in crystallization micro-spark (`WO-191`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuotaReassembleMoteRender {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub u: f32,
    pub post_land_u: Option<f32>,
    pub is_amber_accent: bool,
    pub trail: [(f32, f32); 5],
    pub trail_len: u8,
}

/// Per-bar GPUI Canvas render snapshot extracted each animation frame (`WO-191`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBarRenderFrame {
    pub mode: QuotaTransitionKind,
    pub displayed_pct: f32,
    pub from_pct: f32,
    pub to_pct: f32,
    pub sim_track_w: f32,
    pub pad_left: f32,
    pub pad_top: f32,
    pub track_h: f32,
    pub cutting_arc: Option<QuotaCuttingArcRender>,
    pub needle_sparks: Vec<QuotaNeedleSparkRender>,
    pub reassemble_motes: Vec<QuotaReassembleMoteRender>,
    pub solid_tip: Option<(f32, f32, f32)>,
    pub ghost_band: Option<(f32, f32, f32)>,
    pub specular_sweep_progress: Option<f32>,
    pub is_active: bool,
}

/// Stateful per-bar 60fps particle physics engine (`WO-191`).
#[derive(Debug, Clone)]
pub struct QuotaBarParticleEngine {
    mode: QuotaTransitionKind,
    elapsed_secs: f32,
    from_pct: f32,
    to_pct: f32,
    displayed_pct: f32,
    erode_secs: f32,
    total_secs: f32,
    track_w: f32,
    track_h: f32,
    sweep_started_at: Option<f32>,
    sparks: Vec<QuotaWeldingSpark>,
    sub_sparks: Vec<QuotaSubSpark>,
    reassemble_particles: Vec<QuotaReassembleParticle>,
    rng: Mulberry32,
    total_bounces: u32,
    total_shattered_spawned: u32,
}

impl QuotaBarParticleEngine {
    /// Initializes a high-precision Welding Sparks Dissolve animation from `from_pct` down to `to_pct`.
    pub fn new_dissolve(
        from_pct: f32,
        to_pct: f32,
        delay_secs: f32,
        seed: u32,
        track_w: f32,
        track_h: f32,
    ) -> Self {
        let from_clamped = from_pct.clamp(0.0, 100.0);
        let to_clamped = to_pct.clamp(0.0, 100.0);
        let track_w = track_w.max(120.0);
        let track_h = track_h.max(4.0);
        let abs_delta = (from_clamped - to_clamped).abs();
        let erode_secs = (0.560 + abs_delta * 0.0044).clamp(0.620, 0.880);
        let total_secs = erode_secs + 0.720;

        // 86..=150 velocity-stretched tapered needle sparks sprayed in a directional fan
        let count = ((abs_delta * 3.8 + 80.0).round() as usize).clamp(86, 150);
        let mut rng = Mulberry32::new(seed);
        let bar_center_y = QUOTA_CANVAS_PAD_TOP + track_h * 0.5;
        let base_floor_y = QUOTA_CANVAS_PAD_TOP + track_h + QUOTA_CARD_FLOOR_OFFSET_Y;

        let mut sparks = Vec::with_capacity(count);
        for i in 0..count {
            let frac = (i as f32 + rng.next_f32() * 0.85) / (count as f32);
            let spawn_secs = (frac * erode_secs * 0.985 + (rng.next_f32() - 0.5) * 0.018)
                .clamp(0.0, (erode_secs - 0.008).max(0.001));
            let front_u = (spawn_secs / erode_secs).clamp(0.0, 1.0);
            let front_pct_at_spawn = lerp_f32(from_clamped, to_clamped, ease_out_cubic(front_u));
            let ox = QUOTA_CANVAS_PAD_LEFT + (front_pct_at_spawn / 100.0) * track_w;
            let oy = bar_center_y + (rng.next_f32() - 0.5) * (track_h * 0.72);

            let cone_roll = rng.next_f32();
            let angle_deg = if cone_roll < 0.72 {
                // Primary high-velocity upper-right welding jet (-66°..-12°)
                lerp_f32(-66.0, -12.0, rng.next_f32().powf(0.86))
            } else if cone_roll < 0.92 {
                // Horizontal / low-glancing right-ward stream (-12°..+24°)
                lerp_f32(-12.0, 24.0, rng.next_f32())
            } else {
                // Steep ricochet sparks (-86°..-66°)
                lerp_f32(-86.0, -66.0, rng.next_f32())
            };
            let rad = angle_deg.to_radians();
            let speed = lerp_f32(128.0, 325.0, rng.next_f32().powf(0.72));

            sparks.push(QuotaWeldingSpark {
                spawn_secs,
                life_secs: lerp_f32(0.340, 0.660, rng.next_f32().powf(0.85)),
                dead: false,
                x: ox,
                y: oy,
                prev_x: ox,
                prev_y: oy,
                vx: rad.cos() * speed,
                vy: rad.sin() * speed,
                gravity: lerp_f32(440.0, 640.0, rng.next_f32()),
                drag: lerp_f32(0.95, 1.85, rng.next_f32()),
                width: lerp_f32(1.0, 1.70, rng.next_f32().powf(1.35)),
                streak_factor: lerp_f32(0.030, 0.048, rng.next_f32()),
                floor_y: base_floor_y + lerp_f32(-3.5, 4.0, rng.next_f32()),
                restitution: lerp_f32(0.32, 0.54, rng.next_f32()),
                bounces: 0,
                max_bounces: if rng.next_f32() < 0.65 { 2 } else { 1 },
                can_shatter: rng.next_f32() < 0.48,
                heat_boost: lerp_f32(0.0, 0.14, rng.next_f32()),
                flicker_phase: rng.next_f32() * std::f32::consts::TAU,
            });
        }

        Self {
            mode: QuotaTransitionKind::Dissolve,
            elapsed_secs: -delay_secs.max(0.0),
            from_pct: from_clamped,
            to_pct: to_clamped,
            displayed_pct: from_clamped,
            erode_secs,
            total_secs,
            track_w,
            track_h,
            sweep_started_at: None,
            sparks,
            sub_sparks: Vec::new(),
            reassemble_particles: Vec::new(),
            rng,
            total_bounces: 0,
            total_shattered_spawned: 0,
        }
    }

    /// Initializes a Particle Reassemble (Reform) animation from `from_pct` up to `to_pct`.
    pub fn new_reassemble(
        from_pct: f32,
        to_pct: f32,
        delay_secs: f32,
        seed: u32,
        track_w: f32,
        track_h: f32,
    ) -> Self {
        let from_clamped = from_pct.clamp(0.0, 100.0);
        let to_clamped = to_pct.clamp(0.0, 100.0);
        let track_w = track_w.max(120.0);
        let track_h = track_h.max(4.0);
        let delta = (to_clamped - from_clamped).max(1.0);
        let solid_secs = (0.760 + delta * 0.0038).clamp(0.820, 1.080);
        let total_secs = solid_secs + 0.480;

        let count = ((delta * 4.8 + 46.0).round() as usize).clamp(60, 200);
        let mut rng = Mulberry32::new(seed);
        let seg_start_x = (from_clamped / 100.0) * track_w;
        let seg_end_x = (to_clamped / 100.0) * track_w;
        let canvas_w = track_w + QUOTA_CANVAS_PAD_LEFT + QUOTA_CANVAS_PAD_RIGHT;

        let mut reassemble_particles = Vec::with_capacity(count);
        for i in 0..count {
            let u = ((i as f32 + rng.next_f32() * 0.9) / (count as f32)).clamp(0.0, 1.0);
            let tx = QUOTA_CANVAS_PAD_LEFT + lerp_f32(seg_start_x, seg_end_x, u);
            let ty = QUOTA_CANVAS_PAD_TOP + rng.next_f32() * track_h;

            let from_right = lerp_f32(34.0, 108.0, rng.next_f32().powf(0.78));
            let arc_sign = if rng.next_f32() < 0.54 { -1.0 } else { 1.0 };
            let vert_spread = lerp_f32(5.0, 17.5, rng.next_f32().powf(0.9)) * arc_sign;
            let sx = (tx + from_right).min(canvas_w - 4.0);
            let sy = (ty + vert_spread).clamp(4.0, QUOTA_CANVAS_HEIGHT - 4.0);

            let cx = lerp_f32(sx, tx, lerp_f32(0.36, 0.58, rng.next_f32()))
                + lerp_f32(6.0, 18.0, rng.next_f32());
            let cy = (sy + arc_sign * lerp_f32(3.0, 9.5, rng.next_f32()))
                .clamp(3.0, QUOTA_CANVAS_HEIGHT - 3.0);

            let flight_secs = lerp_f32(0.470, 0.690, rng.next_f32());
            let arrival_secs = lerp_f32(0.210, solid_secs, u.powf(0.88))
                + (rng.next_f32() - 0.5) * 0.044;
            let spawn_secs = (arrival_secs - flight_secs).max(0.0);

            reassemble_particles.push(QuotaReassembleParticle {
                spawn_secs,
                flight_secs,
                arrival_secs: spawn_secs + flight_secs,
                sx,
                sy,
                cx,
                cy,
                tx,
                ty,
                size: lerp_f32(0.95, 2.0, rng.next_f32().powf(1.35)),
                is_amber_accent: rng.next_f32() < 0.24,
            });
        }

        Self {
            mode: QuotaTransitionKind::Reassemble,
            elapsed_secs: -delay_secs.max(0.0),
            from_pct: from_clamped,
            to_pct: to_clamped,
            displayed_pct: from_clamped,
            erode_secs: solid_secs,
            total_secs,
            track_w,
            track_h,
            sweep_started_at: None,
            sparks: Vec::new(),
            sub_sparks: Vec::new(),
            reassemble_particles,
            rng,
            total_bounces: 0,
            total_shattered_spawned: 0,
        }
    }

    #[cfg(test)]
    pub const fn mode(&self) -> QuotaTransitionKind {
        self.mode
    }

    pub const fn is_active(&self) -> bool {
        !matches!(self.mode, QuotaTransitionKind::None)
    }

    #[cfg(test)]
    pub const fn displayed_pct(&self) -> f32 {
        self.displayed_pct
    }

    #[cfg(test)]
    pub fn primary_spark_count(&self) -> usize {
        self.sparks.len()
    }

    #[cfg(test)]
    pub fn sub_spark_count(&self) -> usize {
        self.sub_sparks.len()
    }

    #[cfg(test)]
    pub const fn total_bounces(&self) -> u32 {
        self.total_bounces
    }

    #[cfg(test)]
    pub const fn total_shattered_spawned(&self) -> u32 {
        self.total_shattered_spawned
    }

    #[cfg(test)]
    pub fn sparks(&self) -> &[QuotaWeldingSpark] {
        &self.sparks
    }

    #[cfg(test)]
    pub fn reassemble_particles(&self) -> &[QuotaReassembleParticle] {
        &self.reassemble_particles
    }

    #[cfg(test)]
    pub const fn specular_sweep_fired(&self) -> bool {
        self.sweep_started_at.is_some()
    }

    fn spawn_secondary_shatter(
        &mut self,
        x: f32,
        y: f32,
        parent_vx: f32,
        impact_vy: f32,
        elapsed: f32,
    ) {
        if self.sub_sparks.len() >= 96 {
            return;
        }
        let count = if self.rng.next_f32() < 0.55 { 2 } else { 3 };
        for _ in 0..count {
            let ang_deg = lerp_f32(-152.0, -22.0, self.rng.next_f32());
            let rad = ang_deg.to_radians();
            let spd = (impact_vy * lerp_f32(0.32, 0.62, self.rng.next_f32())
                + lerp_f32(36.0, 92.0, self.rng.next_f32()))
            .clamp(52.0, 165.0);
            self.sub_sparks.push(QuotaSubSpark {
                born_at_secs: elapsed,
                life_secs: lerp_f32(0.155, 0.295, self.rng.next_f32()),
                x,
                y: y - 0.5,
                prev_x: x,
                prev_y: y - 0.5,
                vx: rad.cos() * spd + parent_vx * 0.22,
                vy: rad.sin() * spd,
                gravity: lerp_f32(380.0, 560.0, self.rng.next_f32()),
                drag: lerp_f32(1.6, 2.6, self.rng.next_f32()),
                width: lerp_f32(0.75, 1.12, self.rng.next_f32()),
                streak_factor: lerp_f32(0.018, 0.028, self.rng.next_f32()),
                floor_y: y + 1.5,
            });
            self.total_shattered_spawned = self.total_shattered_spawned.saturating_add(1);
        }
    }

    /// Advances simulation time by `dt_secs` (clamped to `<= 33ms` per physics tick).
    /// Returns `true` while the animation remains active, or `false` once cleanly settled.
    pub fn step(&mut self, dt_secs: f32) -> bool {
        if !self.is_active() {
            return false;
        }
        let dt = dt_secs.clamp(0.0, 0.033);
        self.elapsed_secs += dt;
        if self.elapsed_secs < 0.0 {
            return true;
        }
        if dt <= 0.0 {
            return true;
        }

        match self.mode {
            QuotaTransitionKind::None => false,
            QuotaTransitionKind::Dissolve => self.step_dissolve(dt),
            QuotaTransitionKind::Reassemble => self.step_reassemble(),
        }
    }

    fn step_dissolve(&mut self, dt: f32) -> bool {
        let elapsed = self.elapsed_secs;
        let erode_u = (elapsed / self.erode_secs).clamp(0.0, 1.0);
        self.displayed_pct = lerp_f32(self.from_pct, self.to_pct, ease_out_cubic(erode_u));

        let mut alive_count = 0usize;
        let mut pending_shatters: Vec<(f32, f32, f32, f32)> = Vec::new();

        for p in &mut self.sparks {
            if p.dead {
                continue;
            }
            let age = elapsed - p.spawn_secs;
            if age < 0.0 {
                alive_count += 1;
                continue;
            }
            if age >= p.life_secs {
                p.dead = true;
                continue;
            }
            alive_count += 1;

            p.prev_x = p.x;
            p.prev_y = p.y;

            let drag_mul = (-p.drag * dt).exp();
            p.vx *= drag_mul;
            p.vy = p.vy * drag_mul + p.gravity * dt;
            p.x += p.vx * dt;
            p.y += p.vy * dt;

            if p.vy > 0.0 && p.y >= p.floor_y {
                let impact_vy = p.vy.abs();
                p.y = p.floor_y;
                if p.bounces < p.max_bounces && impact_vy > 34.0 {
                    if p.bounces == 0 && p.can_shatter && impact_vy > 88.0 {
                        pending_shatters.push((p.x, p.y, p.vx, impact_vy));
                    }
                    p.vy = -impact_vy * p.restitution;
                    p.vx = p.vx * 0.72 + (self.rng.next_f32() - 0.42) * 32.0;
                    p.bounces = p.bounces.saturating_add(1);
                    p.heat_boost = (p.heat_boost + 0.14).min(0.24);
                    self.total_bounces = self.total_bounces.saturating_add(1);
                } else {
                    p.vy = 0.0;
                    p.vx *= 0.82;
                }
            }
        }

        for (x, y, parent_vx, impact_vy) in pending_shatters {
            self.spawn_secondary_shatter(x, y, parent_vx, impact_vy, elapsed);
        }

        let mut i = self.sub_sparks.len();
        while i > 0 {
            i -= 1;
            let s = &mut self.sub_sparks[i];
            let age = elapsed - s.born_at_secs;
            if age >= s.life_secs {
                self.sub_sparks.swap_remove(i);
                continue;
            }
            alive_count += 1;
            s.prev_x = s.x;
            s.prev_y = s.y;
            let drag_mul = (-s.drag * dt).exp();
            s.vx *= drag_mul;
            s.vy = s.vy * drag_mul + s.gravity * dt;
            s.x += s.vx * dt;
            s.y += s.vy * dt;
            if s.y > s.floor_y {
                s.y = s.floor_y;
                s.vy = -s.vy.abs() * 0.25;
                s.vx *= 0.65;
            }
        }

        if erode_u >= 1.0 && alive_count == 0 {
            self.displayed_pct = self.to_pct;
            self.mode = QuotaTransitionKind::None;
            return false;
        }
        true
    }

    fn step_reassemble(&mut self) -> bool {
        let elapsed = self.elapsed_secs;
        let solid_start = 0.110_f32;
        let solid_span = (self.erode_secs - solid_start).max(0.300);
        let solid_u = ((elapsed - solid_start) / solid_span).clamp(0.0, 1.0);
        self.displayed_pct = lerp_f32(self.from_pct, self.to_pct, ease_in_out_cubic(solid_u));

        if self.sweep_started_at.is_none() && solid_u >= 0.94 {
            self.sweep_started_at = Some(elapsed);
        }

        let active_particles = self
            .reassemble_particles
            .iter()
            .filter(|p| elapsed - p.arrival_secs <= QUOTA_REASSEMBLE_LOCK_IN_SECS)
            .count();

        let sweep_active = self
            .sweep_started_at
            .is_some_and(|start| elapsed - start < QUOTA_REASSEMBLE_SPECULAR_SECS);

        if solid_u >= 1.0 && active_particles == 0 && !sweep_active && elapsed >= self.total_secs {
            self.displayed_pct = self.to_pct;
            self.mode = QuotaTransitionKind::None;
            return false;
        }
        true
    }

    /// Produces a stateless render snapshot for GPUI Canvas painting on the current frame (`WO-191`).
    pub fn render_frame(&self) -> QuotaBarRenderFrame {
        let elapsed = self.elapsed_secs;
        let mut frame = QuotaBarRenderFrame {
            mode: self.mode,
            displayed_pct: self.displayed_pct,
            from_pct: self.from_pct,
            to_pct: self.to_pct,
            sim_track_w: self.track_w,
            pad_left: QUOTA_CANVAS_PAD_LEFT,
            pad_top: QUOTA_CANVAS_PAD_TOP,
            track_h: self.track_h,
            cutting_arc: None,
            needle_sparks: Vec::new(),
            reassemble_motes: Vec::new(),
            solid_tip: None,
            ghost_band: None,
            specular_sweep_progress: None,
            is_active: self.is_active(),
        };

        if !self.is_active() || elapsed < 0.0 {
            if self.mode == QuotaTransitionKind::Reassemble {
                frame.ghost_band = Some((
                    self.from_pct,
                    (self.to_pct - self.from_pct).max(0.0),
                    1.0,
                ));
            }
            return frame;
        }

        let bar_center_y = QUOTA_CANVAS_PAD_TOP + self.track_h * 0.5;
        let elapsed_ms = elapsed * 1000.0;

        match self.mode {
            QuotaTransitionKind::None => {}
            QuotaTransitionKind::Dissolve => {
                let erode_u = (elapsed / self.erode_secs).clamp(0.0, 1.0);
                if erode_u < 0.996 {
                    let front_x =
                        QUOTA_CANVAS_PAD_LEFT + (self.displayed_pct / 100.0) * self.track_w;
                    let fade_envelope = if erode_u < 0.88 {
                        1.0
                    } else {
                        ((1.0 - erode_u) / 0.12).clamp(0.0, 1.0)
                    };
                    let hf_flicker = 0.78
                        + 0.22 * (elapsed_ms * 0.115).sin() * (elapsed_ms * 0.247).cos();
                    frame.cutting_arc = Some(QuotaCuttingArcRender {
                        front_x,
                        bar_center_y,
                        jx: (elapsed_ms * 0.31).sin() * 0.55,
                        jy: (elapsed_ms * 0.27).cos() * 0.55,
                        intensity: (fade_envelope * hf_flicker).clamp(0.0, 1.0),
                        halo_r: 7.5 + 2.2 * hf_flicker,
                        elapsed_ms,
                        track_h: self.track_h,
                    });
                }

                frame
                    .needle_sparks
                    .reserve(self.sparks.len() + self.sub_sparks.len());
                for p in &self.sparks {
                    if p.dead {
                        continue;
                    }
                    let age = elapsed - p.spawn_secs;
                    if age < 0.0 || age >= p.life_secs {
                        continue;
                    }
                    let life = (age / p.life_secs).clamp(0.0, 1.0);
                    let flicker =
                        0.90 + 0.10 * (elapsed_ms * 0.065 + p.flicker_phase).sin();
                    let heat =
                        ((1.0 - life).powf(0.82) + p.heat_boost * (1.0 - life)).clamp(0.0, 1.0);
                    let fade_out = if life < 0.74 {
                        1.0
                    } else {
                        ((1.0 - life) / 0.26).powf(1.35)
                    };
                    let alpha = (fade_out * flicker * 0.98).clamp(0.0, 1.0);
                    if alpha <= 0.015 {
                        continue;
                    }
                    frame.needle_sparks.push(QuotaNeedleSparkRender {
                        x: p.x,
                        y: p.y,
                        prev_x: p.prev_x,
                        prev_y: p.prev_y,
                        vx: p.vx,
                        vy: p.vy,
                        width: (p.width * (1.0 - 0.32 * life)).max(0.75),
                        streak_factor: p.streak_factor,
                        heat,
                        alpha,
                    });
                }

                for s in &self.sub_sparks {
                    let age = elapsed - s.born_at_secs;
                    if age < 0.0 || age >= s.life_secs {
                        continue;
                    }
                    let life = (age / s.life_secs).clamp(0.0, 1.0);
                    let heat = (0.84 * (1.0 - life)).clamp(0.0, 1.0);
                    let alpha = ((1.0 - life).powf(1.2) * 0.95).clamp(0.0, 1.0);
                    if alpha <= 0.015 {
                        continue;
                    }
                    frame.needle_sparks.push(QuotaNeedleSparkRender {
                        x: s.x,
                        y: s.y,
                        prev_x: s.prev_x,
                        prev_y: s.prev_y,
                        vx: s.vx,
                        vy: s.vy,
                        width: (s.width * (1.0 - 0.25 * life)).max(0.65),
                        streak_factor: s.streak_factor,
                        heat,
                        alpha,
                    });
                }
            }
            QuotaTransitionKind::Reassemble => {
                let solid_start = 0.110_f32;
                let solid_span = (self.erode_secs - solid_start).max(0.300);
                let solid_u = ((elapsed - solid_start) / solid_span).clamp(0.0, 1.0);

                if self.sweep_started_at.is_none() {
                    frame.ghost_band = Some((
                        self.from_pct,
                        (self.to_pct - self.from_pct).max(0.0),
                        1.0,
                    ));
                } else if let Some(sweep_start) = self.sweep_started_at {
                    let sweep_u = ((elapsed - sweep_start) / QUOTA_REASSEMBLE_SPECULAR_SECS)
                        .clamp(0.0, 1.0);
                    if sweep_u < 1.0 {
                        frame.specular_sweep_progress = Some(sweep_u);
                    }
                    let ghost_fade = (1.0 - sweep_u * 2.5).clamp(0.0, 1.0);
                    if ghost_fade > 0.01 {
                        frame.ghost_band = Some((
                            self.from_pct,
                            (self.to_pct - self.from_pct).max(0.0),
                            ghost_fade,
                        ));
                    }
                }

                if solid_u > 0.02 && solid_u < 0.98 {
                    let tip_x =
                        QUOTA_CANVAS_PAD_LEFT + (self.displayed_pct / 100.0) * self.track_w;
                    let tip_alpha = (solid_u * std::f32::consts::PI).sin().clamp(0.0, 1.0);
                    frame.solid_tip = Some((tip_x, bar_center_y, tip_alpha));
                }

                frame.reassemble_motes.reserve(self.reassemble_particles.len());
                for p in &self.reassemble_particles {
                    let age = elapsed - p.spawn_secs;
                    if age < 0.0 {
                        continue;
                    }
                    let post_land = elapsed - p.arrival_secs;
                    if post_land > QUOTA_REASSEMBLE_LOCK_IN_SECS {
                        continue;
                    }
                    if post_land >= 0.0 {
                        let snap_u = (post_land / QUOTA_REASSEMBLE_LOCK_IN_SECS).clamp(0.0, 1.0);
                        frame.reassemble_motes.push(QuotaReassembleMoteRender {
                            x: p.tx,
                            y: p.ty,
                            radius: lerp_f32(p.size * 1.4, p.size * 0.45, snap_u),
                            u: 1.0,
                            post_land_u: Some(snap_u),
                            is_amber_accent: p.is_amber_accent,
                            trail: [(p.tx, p.ty); 5],
                            trail_len: 0,
                        });
                    } else {
                        let u = (age / p.flight_secs).clamp(0.0, 1.0);
                        let (x, y) = p.sample_bezier(u);
                        let mut trail = [(x, y); 5];
                        for (idx, slot) in trail.iter_mut().enumerate() {
                            let step_back = (4 - idx) as f32 * 0.032;
                            *slot = p.sample_bezier((u - step_back).max(0.0));
                        }
                        let radius =
                            p.size * lerp_f32(0.75, 1.05, (u * std::f32::consts::PI * 0.75).sin());
                        frame.reassemble_motes.push(QuotaReassembleMoteRender {
                            x,
                            y,
                            radius,
                            u,
                            post_land_u: None,
                            is_amber_accent: p.is_amber_accent,
                            trail,
                            trail_len: 5,
                        });
                    }
                }
            }
        }

        frame
    }
}

fn fnv1a_seed_u32(key: &str, from_pct: f32, to_pct: f32, generation: u64) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ generation.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for b in key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= u64::from(from_pct.to_bits());
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    hash ^= u64::from(to_pct.to_bits());
    hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    (hash ^ (hash >> 32)) as u32
}

/// Coordinates per-bar welding spark & reassemble animations across an open quota popover (`WO-191`).
#[derive(Debug, Clone, Default)]
pub struct QuotaPopoverParticleManager {
    bars: BTreeMap<String, QuotaBarParticleEngine>,
    open_deltas: BTreeMap<String, QuotaBarOpenDelta>,
    last_step_at: Option<Instant>,
    seed_gen: u64,
}

impl QuotaPopoverParticleManager {
    /// Clears all in-flight animations and open-session delta badges (zero idle repaint cost).
    pub fn clear(&mut self) {
        self.bars.clear();
        self.open_deltas.clear();
        self.last_step_at = None;
    }

    /// Evaluates live quota bars `(key, current_pct, is_leading)` against persisted `last_opened_pct`,
    /// spawns `>= 5.0%` Dissolve / Reassemble engines (unless `reduce_motion`), and returns the
    /// `(key, current_pct)` pairs to persist immediately into `UiPreferences`.
    pub fn evaluate_entries(
        &mut self,
        entries: &[(String, f32, bool)],
        lookup_last_opened: impl Fn(&str) -> Option<f32>,
        reduce_motion: bool,
        track_w_hint: f32,
        now: Instant,
    ) -> Vec<(String, f32)> {
        let mut to_persist = Vec::with_capacity(entries.len());
        let mut animated_index = 0usize;
        self.seed_gen = self.seed_gen.wrapping_add(1);

        for (key, current_pct, is_leading) in entries {
            if !current_pct.is_finite() {
                continue;
            }
            let curr = current_pct.clamp(0.0, 100.0);
            let prev = resolve_quota_baseline_pct(lookup_last_opened(key));
            let kind = classify_quota_transition(prev, curr);
            to_persist.push((key.clone(), curr));

            if kind != QuotaTransitionKind::None || !self.open_deltas.contains_key(key) {
                self.open_deltas.insert(
                    key.clone(),
                    QuotaBarOpenDelta {
                        prev_pct: prev,
                        current_pct: curr,
                        kind,
                    },
                );
            }

            if reduce_motion {
                continue;
            }

            let track_h = if *is_leading { 8.0 } else { 6.0 };
            let seed = fnv1a_seed_u32(key, prev, curr, self.seed_gen);
            match kind {
                QuotaTransitionKind::Dissolve => {
                    let delay = animated_index as f32 * 0.090;
                    animated_index += 1;
                    self.bars.insert(
                        key.clone(),
                        QuotaBarParticleEngine::new_dissolve(
                            prev,
                            curr,
                            delay,
                            seed,
                            track_w_hint,
                            track_h,
                        ),
                    );
                }
                QuotaTransitionKind::Reassemble => {
                    let delay = animated_index as f32 * 0.110;
                    animated_index += 1;
                    self.bars.insert(
                        key.clone(),
                        QuotaBarParticleEngine::new_reassemble(
                            prev,
                            curr,
                            delay,
                            seed,
                            track_w_hint,
                            track_h,
                        ),
                    );
                }
                QuotaTransitionKind::None => {}
            }
        }

        if reduce_motion {
            self.bars.clear();
            self.last_step_at = None;
        } else if !self.bars.is_empty() && self.last_step_at.is_none() {
            self.last_step_at = Some(now);
        }
        to_persist
    }

    /// Advances all active bar particle engines to `now`. Returns `true` if another animation frame
    /// should be scheduled via `window.request_animation_frame()`.
    pub fn step(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion || self.bars.is_empty() {
            self.bars.clear();
            self.last_step_at = None;
            return false;
        }
        let dt = self
            .last_step_at
            .map_or(0.0, |prev| now.saturating_duration_since(prev).as_secs_f32());
        self.last_step_at = Some(now);
        if dt > 0.0 {
            self.bars.retain(|_, engine| engine.step(dt));
        }
        if self.bars.is_empty() {
            self.last_step_at = None;
            false
        } else {
            true
        }
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        !self.bars.is_empty()
    }

    pub fn render_frames(&self) -> BTreeMap<String, QuotaBarRenderFrame> {
        self.bars
            .iter()
            .map(|(k, engine)| (k.clone(), engine.render_frame()))
            .collect()
    }

    pub fn open_deltas(&self) -> BTreeMap<String, QuotaBarOpenDelta> {
        self.open_deltas.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_10_cold_start_ignition_plays_once_and_skips_on_interrupt_or_reduce_motion() {
        let t0 = Instant::now();
        let mut ig = ColdStartIgnitionState::new(true, false, t0);
        assert!(ig.is_active());

        let s0 = ig.sample(t0, false);
        assert!(s0.active);
        assert_eq!(s0.emblem_expand, 0.0);
        assert_eq!(s0.title_wipe, 0.0);
        assert_eq!(s0.dock_trim, 0.0);

        let s_mid = ig.sample(t0 + Duration::from_millis(180), false);
        assert!(s_mid.active);
        assert_eq!(s_mid.emblem_expand, 1.0);
        assert!(s_mid.title_wipe > 0.0 && s_mid.title_wipe < 1.0);
        assert!(s_mid.dock_trim > 0.0 && s_mid.dock_trim < 1.0);

        // Once 350ms finishes, state transitions to Consumed and stops requesting frames.
        let s_end = ig.sample(t0 + COLD_START_IGNITION_DURATION, false);
        assert_eq!(s_end, IgnitionSample::SETTLED);
        assert!(!ig.is_active());

        // Interrupting mid-flight immediately settles & consumes.
        let mut ig_int = ColdStartIgnitionState::new(true, false, t0);
        assert!(ig_int.interrupt());
        assert!(!ig_int.interrupt());
        assert_eq!(
            ig_int.sample(t0 + Duration::from_millis(50), false),
            IgnitionSample::SETTLED
        );

        // reduce_motion == true skips in 0ms.
        let mut ig_red = ColdStartIgnitionState::new(true, true, t0);
        assert!(!ig_red.is_active());
        assert_eq!(ig_red.sample(t0, true), IgnitionSample::SETTLED);

        // Cold-start disabled (e.g., tray reopen or restored thread) never activates.
        let mut ig_skip = ColdStartIgnitionState::new(false, false, t0);
        assert!(!ig_skip.is_active());
        assert_eq!(ig_skip.sample(t0, false), IgnitionSample::SETTLED);
    }

    #[test]
    fn v4_11_button_140ms_sweep_settles_once_and_respects_reduce_motion() {
        let t0 = Instant::now();
        let mut sweep = BottomEdgeSweepState::default();

        // reduce_motion skips triggering completely.
        assert!(!sweep.trigger(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, true));
        assert!(!sweep.is_active_at(t0, true));
        assert_eq!(
            sweep.sample(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, true),
            None
        );

        // Normal trigger runs across 0..140ms then releases state.
        assert!(sweep.trigger(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, false));
        let mid = sweep
            .sample(
                BottomEdgeSweepState::COMPOSER_SEND_KEY,
                t0 + Duration::from_millis(70),
                false,
            )
            .expect("mid-sweep active");
        assert!(mid > 0.0 && mid < 1.0);
        assert!(sweep.is_active_at(t0 + Duration::from_millis(70), false));

        assert_eq!(
            sweep.sample(
                BottomEdgeSweepState::COMPOSER_SEND_KEY,
                t0 + CORE_BUTTON_SWEEP_DURATION,
                false
            ),
            None
        );
        assert!(!sweep.is_active_at(t0 + CORE_BUTTON_SWEEP_DURATION, false));

        // Approval card sweep keys independently.
        let approve_key = BottomEdgeSweepState::approve_key("appr-1");
        assert!(sweep.trigger(approve_key, t0, false));
        let (cid, prog) = sweep
            .sample_active_approval(t0 + Duration::from_millis(50), false)
            .expect("approval sweep active");
        assert_eq!(cid, "appr-1");
        assert!(prog > 0.0 && prog < 1.0);
        assert_eq!(
            sweep.sample_active_approval(t0 + CORE_BUTTON_SWEEP_DURATION, false),
            None
        );
    }

    #[test]
    fn v4_12_critically_damped_spring_zero_overshoot_and_seamless_retarget() {
        use gpui::{SpringConfig, SpringState};

        let policy = critically_damped_spring(0.001);
        assert_eq!(policy.epsilon(), 0.001);
        // Construct matching SpringConfig from gpui-base's Spring::config formula:
        // omega = TAU / response_secs, stiffness = omega^2, damping = 2 * 1.0 * omega.
        let omega = std::f32::consts::TAU / CRITICALLY_DAMPED_SPRING_RESPONSE.as_secs_f32();
        let config = SpringConfig::new(omega * omega, 2.0 * 1.0 * omega, 1.0);
        let (_, zeta) = config.canonical();
        assert!((zeta - 1.0).abs() < 1e-4, "expected damping ratio 1.0, got {zeta}");

        // 1. Travel 0.0 -> 2.0 with zero overshoot.
        let mut state = SpringState {
            position: 0.0,
            velocity: 0.0,
        };
        let dt = 1.0 / 60.0;
        let mut max_pos = 0.0_f32;
        for _ in 0..60 {
            state = config.step(state, 2.0, dt);
            max_pos = max_pos.max(state.position);
            assert!(
                state.position <= 2.0 + 1e-4,
                "critical damping must not overshoot 2.0, got {}",
                state.position
            );
        }
        assert!(config.is_settled(state, 2.0, 0.001));

        // 2. Mid-flight reversal (0.0 -> 2.0, then retargeted to 1.0 at 50ms) carries velocity
        // continuously and converges cleanly without oscillation.
        let mut rev = SpringState {
            position: 0.0,
            velocity: 0.0,
        };
        for _ in 0..3 {
            rev = config.step(rev, 2.0, dt);
        }
        let pos_at_switch = rev.position;
        let vel_at_switch = rev.velocity;
        assert!(pos_at_switch > 0.0 && pos_at_switch < 1.0);
        assert!(vel_at_switch > 0.0);

        let after_one_frame = config.step(rev, 1.0, dt);
        assert!(
            after_one_frame.position > pos_at_switch,
            "spring should preserve momentum before reversing"
        );
        for _ in 0..60 {
            rev = config.step(rev, 1.0, dt);
        }
        assert!(config.is_settled(rev, 1.0, 0.001));

        // 3. Popover pulse curve is strictly valid and monotonic in [0, 1].
        let pulse = popover_pulse_easing();
        assert_eq!(pulse.sample(0.0), 0.0);
        assert!(pulse.sample(0.25) > 0.5, "fast pulse ease-out starts briskly");
        assert_eq!(pulse.sample(1.0), 1.0);
    }

    #[test]
    fn v4_13_turn_start_180ms_and_peer_lock_200ms_settle_once_and_cancel_on_pending_or_reduce_motion() {
        let t0 = Instant::now();
        let mut turn = TurnStartSweepState::default();

        // Optimistic temp ID rekeys cleanly to real ID without restarting.
        assert!(turn.trigger("tmp-1", t0, false));
        turn.rekey("tmp-1", "thr-real");
        let p = turn
            .sample(
                "thr-real",
                ForegroundSignalState::Running,
                t0 + Duration::from_millis(90),
                false,
            )
            .expect("180ms sweep active on real thread");
        assert!(p > 0.0 && p < 1.0);

        // Entering PendingAttention cancels cyan sweep immediately (amber indicator takes over).
        assert_eq!(
            turn.sample(
                "thr-real",
                ForegroundSignalState::PendingAttention,
                t0 + Duration::from_millis(100),
                false
            ),
            None
        );
        assert!(!turn.is_active_at(t0 + Duration::from_millis(100), false));

        // Re-trigger and finish at 180ms.
        assert!(turn.trigger("thr-2", t0, false));
        assert_eq!(
            turn.sample(
                "thr-2",
                ForegroundSignalState::Running,
                t0 + TURN_START_SWEEP_DURATION,
                false
            ),
            None
        );
        assert!(!turn.is_active_at(t0 + TURN_START_SWEEP_DURATION, false));

        // reduce_motion skips turn sweep.
        assert!(!turn.trigger("thr-3", t0, true));

        // Peer 200ms lock feedback.
        let mut peer_lock = PeerLockFeedbackState::default();
        assert!(!peer_lock.trigger("host-a", t0, true));
        assert!(peer_lock.trigger("host-a", t0, false));
        assert!(peer_lock.trigger(PeerLockFeedbackState::RELAY_KEY, t0, false));
        assert!(
            peer_lock
                .sample("host-a", t0 + Duration::from_millis(100), false)
                .is_some()
        );
        assert_eq!(
            peer_lock.sample("host-a", t0 + PEER_LOCK_FEEDBACK_DURATION, false),
            None
        );
        assert!(!peer_lock.prune_and_is_active(t0 + PEER_LOCK_FEEDBACK_DURATION, false));
    }

    #[test]
    fn v4_reduce_motion_0ms_settle_and_zero_idle_repaint_contract() {
        // Finite duration bounds per V4-10..V4-13.
        assert!(
            COLD_START_IGNITION_DURATION >= Duration::from_millis(320)
                && COLD_START_IGNITION_DURATION <= Duration::from_millis(360)
        );
        assert_eq!(CORE_BUTTON_SWEEP_DURATION, Duration::from_millis(140));
        assert!(
            CRITICALLY_DAMPED_SPRING_RESPONSE >= Duration::from_millis(180)
                && CRITICALLY_DAMPED_SPRING_RESPONSE <= Duration::from_millis(220)
        );
        assert!(
            POPOVER_PULSE_DURATION >= Duration::from_millis(90)
                && POPOVER_PULSE_DURATION <= Duration::from_millis(120)
        );
        assert_eq!(TURN_START_SWEEP_DURATION, Duration::from_millis(180));
        assert_eq!(PEER_LOCK_FEEDBACK_DURATION, Duration::from_millis(200));

        // Popover pulse ease-out is monotonic without overshoot.
        let pulse = popover_pulse_easing();
        let mut prev = 0.0_f32;
        for step in 0..=20 {
            let t = step as f32 / 20.0;
            let v = pulse.sample(t);
            assert!(v >= prev - 1e-5 && v <= 1.0 + 1e-5, "step {t}: {v}");
            prev = v;
        }
        assert!(pulse.sample(0.25) > 0.7);
        assert_eq!(pulse.sample(1.0), 1.0);

        // Switching reduce_motion to true settles every active channel in 0ms and stops repaints.
        let t0 = Instant::now();
        let mut ig = ColdStartIgnitionState::new(true, false, t0);
        let mut btn_sweep = BottomEdgeSweepState::default();
        let mut turn_sweep = TurnStartSweepState::default();
        let mut peer_lock = PeerLockFeedbackState::default();

        assert!(btn_sweep.trigger(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, false));
        assert!(turn_sweep.trigger("thr-1", t0, false));
        assert!(peer_lock.trigger("host-1", t0, false));

        // Mid-flight at +40ms: normal mode reports active; reduce_motion=true settles all in 0ms.
        let mid = t0 + Duration::from_millis(40);
        assert!(btn_sweep.is_active_at(mid, false));
        assert!(turn_sweep.is_active_at(mid, false));
        assert!(peer_lock.prune_and_is_active(mid, false));

        assert_eq!(ig.sample(mid, true), IgnitionSample::SETTLED);
        assert_eq!(
            btn_sweep.sample(BottomEdgeSweepState::COMPOSER_SEND_KEY, mid, true),
            None
        );
        assert!(!btn_sweep.is_active_at(mid, true));
        assert_eq!(
            turn_sweep.sample("thr-1", ForegroundSignalState::Running, mid, true),
            None
        );
        assert!(!turn_sweep.is_active_at(mid, true));
        assert_eq!(peer_lock.sample("host-1", mid, true), None);
        assert!(!peer_lock.prune_and_is_active(mid, true));
    }

    #[test]
    fn wo191_quota_threshold_three_state_classification_and_boundaries() {
        // Prompt-specified core scenarios
        assert_eq!(classify_quota_transition(82.0, 68.0), QuotaTransitionKind::Dissolve); // -14%
        assert_eq!(classify_quota_transition(80.0, 77.0), QuotaTransitionKind::None); // -3%
        assert_eq!(classify_quota_transition(80.0, 83.0), QuotaTransitionKind::None); // +3%
        assert_eq!(classify_quota_transition(52.0, 76.0), QuotaTransitionKind::Reassemble); // +24%

        // Exact +/-5.0% boundaries (including fractional 0.1% steps)
        assert_eq!(classify_quota_transition(80.0, 75.0), QuotaTransitionKind::Dissolve);
        assert_eq!(classify_quota_transition(80.0, 85.0), QuotaTransitionKind::Reassemble);
        assert_eq!(classify_quota_transition(72.3, 67.3), QuotaTransitionKind::Dissolve);
        assert_eq!(classify_quota_transition(67.3, 72.3), QuotaTransitionKind::Reassemble);

        // Strictly inside (-5%, +5%) remains silent
        assert_eq!(classify_quota_transition(80.0, 75.1), QuotaTransitionKind::None);
        assert_eq!(classify_quota_transition(80.0, 84.9), QuotaTransitionKind::None);
        assert_eq!(classify_quota_transition(68.0, 68.0), QuotaTransitionKind::None);

        // Non-finite inputs never trigger spurious animations
        assert_eq!(classify_quota_transition(f32::NAN, 50.0), QuotaTransitionKind::None);
        assert_eq!(classify_quota_transition(50.0, f32::INFINITY), QuotaTransitionKind::None);

        // Missing persisted baseline defaults cleanly to 100.0%
        assert_eq!(resolve_quota_baseline_pct(None), 100.0);
        assert_eq!(resolve_quota_baseline_pct(Some(74.5)), 74.5);
        assert_eq!(resolve_quota_baseline_pct(Some(120.0)), 100.0);
    }

    #[test]
    fn wo191_welding_sparks_physics_gravity_floor_bounce_and_secondary_shatter() {
        let mut engine = QuotaBarParticleEngine::new_dissolve(82.0, 68.0, 0.0, 0x1910_0001, 380.0, 8.0);
        assert_eq!(engine.mode(), QuotaTransitionKind::Dissolve);
        assert!(engine.is_active());
        // Spark count sits cleanly inside the 80..=150 specification
        assert!(
            (80..=150).contains(&engine.primary_spark_count()),
            "expected 80..=150 primary sparks, got {}",
            engine.primary_spark_count()
        );
        // Every primary spark needle width sits cleanly in 1.0..=1.7px
        for sp in engine.sparks() {
            assert!((1.0..=1.71).contains(&sp.width), "unexpected spark width {}", sp.width);
            assert!(sp.gravity >= 440.0);
        }

        // Verify dark & light blackbody color ramps and arc core colors
        let dark = QuotaParticlePalette::for_theme(ThemeMode::Dark);
        let light = QuotaParticlePalette::for_theme(ThemeMode::Light);
        assert_eq!(dark.arc_core, [255, 253, 245]); // #FFFDF5
        assert_eq!(dark.arc_gold, [255, 224, 130]); // #FFE082
        assert_eq!(dark.blackbody_color(1.0), [255, 253, 247]); // #FFFDF7
        assert_eq!(dark.blackbody_color(0.76), [255, 213, 106]); // #FFD56A
        assert_eq!(dark.blackbody_color(0.42), [255, 138, 43]); // #FF8A2B
        assert_eq!(dark.blackbody_color(0.0), [217, 68, 24]); // #D94418
        assert!(light.is_light);
        assert_eq!(light.reform_jade, [24, 97, 83]); // #186153
        assert_eq!(light.reform_amber, [140, 74, 14]); // #8C4A0E

        // Step at 60fps: observe cutting arc, downward gravity parabola, floor bounces, and secondary shatter
        let dt = 1.0 / 60.0;
        let mut saw_arc = false;
        let mut saw_active_sparks = false;
        let mut saw_downward_fall = false;
        let mut saw_live_sub_sparks = false;
        let mut prev_pct = 82.0_f32;

        for _ in 0..180 {
            let active = engine.step(dt);
            let frame = engine.render_frame();
            assert!(
                frame.displayed_pct <= prev_pct + 1e-4 && frame.displayed_pct >= 68.0 - 1e-4,
                "dissolve bar must shrink monotonically from 82 -> 68, got {}",
                frame.displayed_pct
            );
            prev_pct = frame.displayed_pct;
            if frame.cutting_arc.is_some() {
                saw_arc = true;
            }
            if !frame.needle_sparks.is_empty() {
                saw_active_sparks = true;
            }
            if engine.sparks().iter().any(|s| !s.dead && s.vy > 80.0 && s.y > s.prev_y) {
                saw_downward_fall = true;
            }
            if engine.sub_spark_count() > 0 {
                saw_live_sub_sparks = true;
            }
            if !active {
                break;
            }
        }

        assert!(saw_arc, "expected retracting cutting electric arc");
        assert!(saw_active_sparks, "expected active needle sparks in render frame");
        assert!(saw_downward_fall, "expected gravity-driven downward parabola motion");
        assert!(
            engine.total_bounces() > 0,
            "expected welding sparks to bounce off the virtual card floor"
        );
        assert!(
            engine.total_shattered_spawned() >= 2 && saw_live_sub_sparks,
            "expected floor impacts to shatter secondary micro-stars, got {}",
            engine.total_shattered_spawned()
        );
        assert!(!engine.is_active(), "dissolve must settle cleanly with zero idle frames");
        assert!((engine.displayed_pct() - 68.0).abs() < 1e-3);
    }

    #[test]
    fn wo191_particle_reassemble_bezier_convergence_specular_sweep_and_settle() {
        let mut engine =
            QuotaBarParticleEngine::new_reassemble(52.0, 76.0, 0.0, 0x1910_0002, 380.0, 8.0);
        assert_eq!(engine.mode(), QuotaTransitionKind::Reassemble);
        assert!(engine.is_active());
        assert!(!engine.reassemble_particles().is_empty());

        // Pure Bézier endpoint invariant: every particle departs right-side void and locks cleanly
        // onto its exact target point `(tx, ty)` inside the added `[52%..76%]` segment.
        let seg_start_x = QUOTA_CANVAS_PAD_LEFT + 0.52 * 380.0;
        let seg_end_x = QUOTA_CANVAS_PAD_LEFT + 0.76 * 380.0;
        for p in engine.reassemble_particles() {
            let (x0, y0) = p.sample_bezier(0.0);
            let (x1, y1) = p.sample_bezier(1.0);
            assert!((x0 - p.sx).abs() < 1e-3 && (y0 - p.sy).abs() < 1e-3);
            assert!((x1 - p.tx).abs() < 1e-3 && (y1 - p.ty).abs() < 1e-3);
            assert!(p.sx > p.tx, "particles must flow inward from right void");
            assert!(
                p.tx >= seg_start_x - 1e-2 && p.tx <= seg_end_x + 1e-2,
                "target x {} outside added segment [{seg_start_x}..{seg_end_x}]",
                p.tx
            );
        }

        // Step at 60fps: verify monotonic bar solidification, active motes, specular sweep, and settle
        let dt = 1.0 / 60.0;
        let mut prev_pct = 52.0_f32;
        let mut saw_motes = false;
        let mut saw_ghost = false;
        let mut saw_specular = false;

        for _ in 0..200 {
            let active = engine.step(dt);
            let frame = engine.render_frame();
            assert!(
                frame.displayed_pct >= prev_pct - 1e-4 && frame.displayed_pct <= 76.0 + 1e-4,
                "reassemble bar must grow monotonically from 52 -> 76, got {}",
                frame.displayed_pct
            );
            prev_pct = frame.displayed_pct;
            if !frame.reassemble_motes.is_empty() {
                saw_motes = true;
            }
            if frame.ghost_band.is_some() {
                saw_ghost = true;
            }
            if frame.specular_sweep_progress.is_some() {
                saw_specular = true;
            }
            if !active {
                break;
            }
        }

        assert!(saw_motes, "expected converging reassemble particles");
        assert!(saw_ghost, "expected subtle ghost target band during solidification");
        assert!(
            saw_specular && engine.specular_sweep_fired(),
            "expected specular highlight sweep on lock-in"
        );
        assert!(!engine.is_active(), "reassemble must settle cleanly with zero idle frames");
        assert!((engine.displayed_pct() - 76.0).abs() < 1e-3);
    }

    #[test]
    fn wo191_popover_particle_manager_cross_reopen_no_replay_and_reduce_motion() {
        let t0 = Instant::now();
        let mut persisted: BTreeMap<String, f32> = BTreeMap::from([
            ("agy:0:5h:5h".into(), 82.0),
            ("agy:0:7d:weekly".into(), 74.0),
            ("agy:1:model:5h".into(), 52.0),
        ]);
        let live = vec![
            ("agy:0:5h:5h".to_string(), 68.0_f32, true),       // -14% -> Dissolve
            ("agy:0:7d:weekly".to_string(), 72.0_f32, false),  // -2% -> None (silent)
            ("agy:1:model:5h".to_string(), 76.0_f32, false),   // +24% -> Reassemble
        ];

        // 1. First open evaluates all 3 bars, triggers Dissolve & Reassemble, skips silent bar.
        let mut mgr = QuotaPopoverParticleManager::default();
        let to_save = mgr.evaluate_entries(
            &live,
            |k| persisted.get(k).copied(),
            false,
            380.0,
            t0,
        );
        assert!(mgr.is_active());
        let frames = mgr.render_frames();
        assert_eq!(frames.get("agy:0:5h:5h").map(|f| f.mode), Some(QuotaTransitionKind::Dissolve));
        assert!(!frames.contains_key("agy:0:7d:weekly"));
        assert_eq!(
            frames.get("agy:1:model:5h").map(|f| f.mode),
            Some(QuotaTransitionKind::Reassemble)
        );
        // Commit persisted snapshot immediately upon open.
        for (k, v) in to_save {
            persisted.insert(k, v);
        }
        assert_eq!(persisted.get("agy:0:5h:5h"), Some(&68.0));
        assert_eq!(persisted.get("agy:0:7d:weekly"), Some(&72.0));
        assert_eq!(persisted.get("agy:1:model:5h"), Some(&76.0));

        // 2. Closing & reopening immediately with unchanged live quota does NOT replay animations.
        mgr.clear();
        assert!(!mgr.is_active());
        let _ = mgr.evaluate_entries(
            &live,
            |k| persisted.get(k).copied(),
            false,
            380.0,
            t0 + Duration::from_secs(1),
        );
        assert!(!mgr.is_active(), "reopening without >=5% delta must not replay");

        // 3. With reduce_motion = true, even a -30% drop settles statically in 0ms while still
        //    persisting the fresh snapshot.
        let big_drop = vec![("agy:0:5h:5h".to_string(), 38.0_f32, true)];
        let to_save_rm = mgr.evaluate_entries(
            &big_drop,
            |k| persisted.get(k).copied(),
            true,
            380.0,
            t0 + Duration::from_secs(2),
        );
        assert!(!mgr.is_active());
        assert!(!mgr.step(t0 + Duration::from_secs(2), true));
        assert_eq!(to_save_rm, vec![("agy:0:5h:5h".to_string(), 38.0)]);
    }
}
