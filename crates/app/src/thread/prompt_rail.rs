//! Right-edge Scheme C live "same-height scrub-peek" Prompt Rail (`WO-174` / `WO-178`), with
//! invisible fixed-200 DIP forgiving exit, click-to-lock + `↩ 原处` return bookmark, `Esc` cancel,
//! and smart multi-modal prompt fallback summaries (never emitting `（无文本提问）`).
use gpui::{
    AnyElement, Bounds, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ListState,
    MouseButton, MouseDownEvent, ParentElement, PathBuilder, Pixels, Rgba, ScrollEvent,
    StatefulInteractiveElement, Styled, WeakEntity, Window, canvas, div, fill, point,
    prelude::FluentBuilder as _, px, size,
};
use std::ops::Range;
use workbench_core::model::{
    DEFAULT_PROMPT_PREVIEW_MAX_CHARS, ThreadPromptAnchor, ThreadSummary, TranscriptItem,
    is_user_or_parent_prompt_item, split_trailing_file_paths, summarize_user_prompt_for_anchor,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;

const PROMPT_RAIL_MIN_VIEWPORT_WIDTH: f32 = 820.;
const PROMPT_RAIL_MIN_MAIN_WIDTH: f32 = 480.;
/// Legacy baseline lane width (DIP) used by `rail_right` & resizer clearance invariants (`WO-009`/`WO-060`).
const HIT: f32 = 24.;
/// Right-edge inset bounds (DIP): 10 DIP breathing room on wide panes, tightening to 4 DIP
/// beside the scrollbar when the reading column is expanded to maximum width.
const RAIL_RIGHT_MIN: f32 = 4.;
const RAIL_RIGHT_EDGE: f32 = 10.;

/// Wide, easy-to-reach Scheme C right-edge minimap/rail hot zone width (DIP, `32..=44px`, `WO-174`).
pub const SCRUB_RAIL_WIDTH: f32 = 38.0;
/// Top/bottom inset (DIP) of the Scheme C scrub rail inside the transcript viewport.
pub const SCRUB_RAIL_VERTICAL_INSET: f32 = 8.0;
/// Fixed invisible forgiving keep-alive zone width (DIP) along the right edge of the transcript
/// viewport (`WO-178`). Naturally clamped to the viewport width when narrower than `200.0` DIP.
pub const SCRUB_FORGIVING_WIDTH_PX: f32 = 200.0;
/// Tiny vertical hysteresis (DIP) preventing accidental band flicker during horizontal drift.
pub const SCRUB_BAND_HYSTERESIS_PX: f32 = 2.5;
/// Gentle dimming opacity applied to non-target turns while scrubbing (`WO-174`).
pub const SCRUB_DIM_OPACITY: f32 = 0.28;
/// Top safety clearance (DIP) for same-height target bubble alignment (clears top status pill).
pub const SCRUB_TARGET_TOP_MARGIN: f32 = 44.0;
/// Bottom safety clearance (DIP) for same-height target bubble alignment.
pub const SCRUB_TARGET_BOTTOM_MARGIN: f32 = 14.0;
/// Manual scroll delta (DIP) after click-to-lock that auto-dismisses the `↩ 原处` bookmark.
pub const SCRUB_MANUAL_SCROLL_DISMISS_PX: f32 = 24.0;
/// Cap on rendered minimap tick DOM nodes so huge (500+ turn) threads stay locked at 60fps.
const MAX_RENDERED_MINIMAP_MARKS: usize = 64;
const UNLOADED_CARD_WIDTH: f32 = 420.0;
const UNLOADED_CARD_ESTIMATED_HEIGHT: f32 = 112.0;
const PROMPT_RAIL_PREVIEW_MARGIN: f32 = 12.;

/// Fixed center-to-center vertical pitch (DIP) retained for `WO-060` layout geometry tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_PITCH_DEFAULT: f32 = 11.;
/// Maximum visible ticks in one compact cluster retained for `WO-060` tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const MAX_VISIBLE_TICKS: usize = 36;
#[cfg_attr(not(test), allow(dead_code))]
const CLUSTER_VERTICAL_MARGIN: f32 = 24.;

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_WIDTH_REST: f32 = 10.;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_WIDTH_ACTIVE_REST: f32 = 14.;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_WIDTH_WAVE_0: f32 = 29.;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_WIDTH_WAVE_1: f32 = 21.;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_WIDTH_WAVE_2: f32 = 15.;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_THICKNESS_REST: f32 = 2.;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_THICKNESS_EMPHASIS: f32 = 2.5;

/// Visual & behavioral state of one tick on the Prompt Anchor Rail (`WO-028`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAnchorTickState {
    LoadingTarget,
    Active,
    Loaded,
    Unloaded,
}

impl PromptAnchorTickState {
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::LoadingTarget => "正在加载…",
            Self::Active => "当前位置",
            Self::Loaded => "已加载",
            Self::Unloaded => "历史回合 · 单击加载",
        }
    }
}

/// Visual glyph category for one prompt turn on the right-edge minimap (`WO-174`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAnchorGlyphKind {
    Image,
    Annotation,
    File,
    Skill,
    Text,
}

/// Transcript viewport rectangle in window DIP coordinates (`WO-174`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl ViewportRect {
    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        Self {
            left: f32::from(bounds.origin.x),
            top: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        }
    }

    pub fn right(self) -> f32 {
        self.left + self.width
    }

    pub fn bottom(self) -> f32 {
        self.top + self.height
    }

    pub fn is_valid(self) -> bool {
        self.left.is_finite()
            && self.top.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// Returns `true` when the Prompt Anchor Rail has at least one anchor and enough horizontal space
/// to dock cleanly in the right gutter without obscuring the reading column.
pub fn should_show_prompt_anchor_rail(
    anchor_count: usize,
    viewport_width: f32,
    main_width: f32,
) -> bool {
    anchor_count > 0
        && viewport_width.is_finite()
        && main_width.is_finite()
        && viewport_width >= PROMPT_RAIL_MIN_VIEWPORT_WIDTH
        && main_width >= PROMPT_RAIL_MIN_MAIN_WIDTH
}

/// Computes the rail's right inset (DIP) along the main conversation pane's right edge while
/// guaranteeing clearance from both the 4 DIP scrollbar track and the symmetric reading-column
/// resizer handle (`right_off = gutter - 4`, `wo_009`).
pub(crate) fn rail_right(main_width: f32, content_width: f32) -> f32 {
    let gutter = ((main_width - content_width) / 2.).max(32.);
    (gutter - (HIT + 4.)).clamp(RAIL_RIGHT_MIN, RAIL_RIGHT_EDGE)
}

/// Returns `true` if `pointer` lies inside the right-edge rail hot zone that immediately enters
/// Scheme C live Scrub-Peek mode (zero delay, `WO-174`).
pub fn is_in_scrub_rail_entry_zone(
    vp: ViewportRect,
    rail_right_inset: f32,
    pointer_x: f32,
    pointer_y: f32,
) -> bool {
    if !vp.is_valid() || !pointer_x.is_finite() || !pointer_y.is_finite() {
        return false;
    }
    if pointer_y < vp.top || pointer_y > vp.bottom() {
        return false;
    }
    let inset = rail_right_inset.max(0.0);
    let entry_left = (vp.right() - inset - SCRUB_RAIL_WIDTH).max(vp.left);
    pointer_x >= entry_left && pointer_x <= vp.right()
}

/// Resolves the effective invisible forgiving keep-alive zone width (DIP) for a given transcript
/// viewport width (`WO-178`): fixed [`SCRUB_FORGIVING_WIDTH_PX`] (`200.0` DIP), naturally clamped
/// to `viewport_width` when narrower than `200.0` DIP.
///
/// Shared by both [`is_in_scrub_forgiving_zone`] and the invisible click/wheel catcher so exit
/// hit-testing and click capture never diverge.
pub fn scrub_forgiving_zone_width(viewport_width: f32) -> f32 {
    if !viewport_width.is_finite() || viewport_width <= 0.0 {
        return 0.0;
    }
    viewport_width.min(SCRUB_FORGIVING_WIDTH_PX)
}

/// Returns `true` if `pointer` stays inside the invisible forgiving keep-alive zone (`WO-178`):
/// horizontally within the rightmost [`SCRUB_FORGIVING_WIDTH_PX`] (`200.0` DIP, naturally clamped
/// to `vp.width` when narrower) of the transcript viewport and vertically within `[top, bottom]`.
///
/// Moving left past the 200 DIP threshold, or leaving the top/bottom/right edges of the transcript
/// viewport, returns `false` so Scrub-Peek exits and restores the pre-scrub scroll position.
pub fn is_in_scrub_forgiving_zone(vp: ViewportRect, pointer_x: f32, pointer_y: f32) -> bool {
    if !vp.is_valid() || !pointer_x.is_finite() || !pointer_y.is_finite() {
        return false;
    }
    if pointer_y < vp.top || pointer_y > vp.bottom() {
        return false;
    }
    let forgiving_w = scrub_forgiving_zone_width(vp.width);
    let keep_left = if vp.width <= SCRUB_FORGIVING_WIDTH_PX {
        vp.left
    } else {
        (vp.right() - forgiving_w).max(vp.left)
    };
    pointer_x >= keep_left && pointer_x <= vp.right()
}

/// Maps pointer Y (relative to the rail's top edge) to a 0-based prompt anchor index in O(1) time
/// with small vertical hysteresis so horizontal drift inside the forgiving zone never jitters.
pub fn scrub_anchor_index_for_y(
    anchor_count: usize,
    rail_height: f32,
    local_y: f32,
    current_index: Option<usize>,
) -> Option<usize> {
    if anchor_count == 0 || !rail_height.is_finite() || rail_height <= 0.0 {
        return None;
    }
    let clamped_y = if local_y.is_finite() {
        local_y.clamp(0.0, (rail_height - 0.001).max(0.0))
    } else {
        0.0
    };
    let band_h = rail_height / anchor_count as f32;
    if let Some(cur) = current_index
        && cur < anchor_count
    {
        let c0 = cur as f32 * band_h;
        let c1 = c0 + band_h;
        let hyst = SCRUB_BAND_HYSTERESIS_PX.min(band_h * 0.25);
        if clamped_y >= c0 - hyst && clamped_y <= c1 + hyst {
            return Some(cur);
        }
    }
    let idx = ((clamped_y / band_h).floor() as usize).min(anchor_count - 1);
    Some(idx)
}

/// Computes the desired viewport-local `top` (DIP) for the target user bubble so its vertical center
/// aligns with `cursor_vp_y`, while smoothly clamping near the top and bottom edges (`WO-174`).
pub fn compute_same_height_target_top(
    cursor_vp_y: f32,
    item_height: f32,
    viewport_height: f32,
) -> f32 {
    if !viewport_height.is_finite() || viewport_height <= 0.0 {
        return 0.0;
    }
    let h = if item_height.is_finite() {
        item_height.max(0.0)
    } else {
        0.0
    };
    let top_margin = SCRUB_TARGET_TOP_MARGIN.min(viewport_height * 0.25);
    let bottom_margin = SCRUB_TARGET_BOTTOM_MARGIN.min(viewport_height * 0.25);
    let usable = viewport_height - top_margin - bottom_margin;
    if h < usable {
        let min_top = top_margin;
        let max_top = (viewport_height - h - bottom_margin).max(min_top);
        let desired = cursor_vp_y - h * 0.5;
        desired.clamp(min_top, max_top)
    } else {
        top_margin
    }
}

/// Resolves the raw transcript index range `[user_ix..next_user_ix)` belonging to the turn owned
/// by `target_item_id`, so that turn stays at full opacity while all other turns softly dim.
#[cfg_attr(not(test), allow(dead_code))]
pub fn resolve_scrub_target_turn_raw_range(
    transcript: &[TranscriptItem],
    target_item_id: &str,
) -> Option<Range<usize>> {
    let start = transcript
        .iter()
        .position(|item| item.id() == target_item_id)?;
    let end = transcript[start + 1..]
        .iter()
        .position(is_user_or_parent_prompt_item)
        .map_or(transcript.len(), |offset| start + 1 + offset);
    Some(start..end)
}

/// Returns a guaranteed non-empty human-readable summary for `anchor` following the priority order
/// `正文 → Skill → 批注引文 → 截图/附件文件名 → 第 #N 轮提问` (`WO-174`).
/// Never returns `（无文本提问）`.
pub fn resolve_prompt_anchor_summary(
    anchor: &ThreadPromptAnchor,
    loaded_item: Option<&TranscriptItem>,
) -> String {
    if let Some(TranscriptItem::UserMessage {
        content,
        references,
        annotations,
        images,
        ..
    }) = loaded_item
    {
        return summarize_user_prompt_for_anchor(
            content,
            references,
            annotations,
            images,
            anchor.turn_index,
            DEFAULT_PROMPT_PREVIEW_MAX_CHARS,
        );
    }
    let trimmed = anchor.prompt_preview.trim();
    if !trimmed.is_empty() && trimmed != "（无文本提问）" {
        return trimmed.to_string();
    }
    let turn = anchor.turn_index.max(1);
    format!("第 #{turn} 轮提问")
}

/// Classifies the primary minimap glyph for one prompt turn with zero disk IO (`WO-174`).
pub fn classify_prompt_anchor_glyph(
    anchor: &ThreadPromptAnchor,
    loaded_item: Option<&TranscriptItem>,
) -> PromptAnchorGlyphKind {
    if let Some(TranscriptItem::UserMessage {
        content,
        references,
        annotations,
        images,
        ..
    }) = loaded_item
    {
        if !images.is_empty() {
            return PromptAnchorGlyphKind::Image;
        }
        if !annotations.is_empty()
            || !references.is_empty()
            || content.contains("<user_annotations>")
            || content.contains("<referenced_excerpts>")
        {
            return PromptAnchorGlyphKind::Annotation;
        }
        let (body, files) = split_trailing_file_paths(content);
        let trimmed = content.trim();
        let is_pure_skill = trimmed.starts_with("/skill:")
            || trimmed.starts_with('$')
            || (trimmed.starts_with('/')
                && !trimmed[1..].contains('/')
                && !trimmed[1..].contains('.')
                && !trimmed[1..].contains(char::is_whitespace));
        if !files.is_empty() && !is_pure_skill {
            return PromptAnchorGlyphKind::File;
        }
        let body_trim = body.trim();
        if body_trim.starts_with("/skill:")
            || body_trim.starts_with('$')
            || (body_trim.starts_with('/')
                && body_trim
                    .split_whitespace()
                    .next()
                    .is_some_and(|tok| !tok[1..].contains('/') && !tok[1..].contains('.')))
        {
            return PromptAnchorGlyphKind::Skill;
        }
        return PromptAnchorGlyphKind::Text;
    }

    let preview = anchor.prompt_preview.trim();
    if preview.starts_with("截图") || preview.starts_with("[图片") {
        PromptAnchorGlyphKind::Image
    } else if preview.starts_with('「')
        || preview.starts_with('❝')
        || preview.starts_with("批注：")
        || preview.starts_with("引用：")
    {
        PromptAnchorGlyphKind::Annotation
    } else if preview.starts_with("附件") {
        PromptAnchorGlyphKind::File
    } else if preview.starts_with("/skill:")
        || preview.starts_with('$')
        || (preview.starts_with('/')
            && preview
                .split_whitespace()
                .next()
                .is_some_and(|tok| tok.len() >= 3 && !tok[1..].contains('/') && !tok[1..].contains('.')))
    {
        PromptAnchorGlyphKind::Skill
    } else {
        PromptAnchorGlyphKind::Text
    }
}

/// Snapshot of the transcript scroll state captured right before entering Scrub-Peek (`WO-174`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScrubOriginSnapshot {
    pub was_at_bottom: bool,
    pub logical_item_ix: usize,
    pub logical_offset_px: f32,
    pub top_item_id: Option<String>,
    pub top_item_offset_px: f32,
    pub origin_anchor_index: Option<usize>,
}

/// Live Scrub-Peek state while pointer is active on the rail or inside the invisible 200 DIP zone.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivePromptScrub {
    pub thread_id: String,
    pub origin: ScrubOriginSnapshot,
    pub target_anchor_index: usize,
    pub target_item_id: String,
    pub target_item_seq: i64,
    pub target_loaded: bool,
    /// Cursor Y in transcript viewport coordinates (`0..viewport_height`).
    pub cursor_vp_y: f32,
    pub alignment_settled: bool,
    pub alignment_attempts: u8,
}

/// Post-click bookmark enabling one-click `↩ 原处` return to the pre-scrub scroll position (`WO-174`).
#[derive(Debug, Clone, PartialEq)]
pub struct ReturnOriginBookmark {
    pub thread_id: String,
    pub origin: ScrubOriginSnapshot,
    pub locked_item_id: String,
    pub locked_scroll_item_ix: Option<usize>,
    pub locked_scroll_offset_px: f32,
}

/// Outcome of processing one pointer-move event through [`PromptScrubState::on_pointer_move`].
#[derive(Debug, Clone, PartialEq)]
pub enum ScrubMoveOutcome {
    Noop,
    Entered {
        target_index: usize,
        target_item_id: String,
        target_loaded: bool,
    },
    TargetChanged {
        target_index: usize,
        target_item_id: String,
        target_loaded: bool,
    },
    CursorMoved,
    ExitedAndRestore(ScrubOriginSnapshot),
}

/// Outcome of clicking to lock the current scrub target (`WO-174`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrubLockOutcome {
    pub anchor_index: usize,
    pub item_id: String,
    pub item_seq: i64,
    pub loaded: bool,
}

/// Authoritative state machine for Scheme C live Scrub-Peek and `↩ 原处` bookmark (`WO-174` / `WO-178`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptScrubState {
    pub active: Option<ActivePromptScrub>,
    pub bookmark: Option<ReturnOriginBookmark>,
    /// Completely suppresses re-entering Scrub-Peek after click-to-lock until the pointer leaves
    /// the right-edge 200 DIP forgiving zone (or exits the transcript viewport bounds) (`WO-178`).
    pub suppressed_until_leave: bool,
    /// Guard set during programmatic scrub/restore scrolls so scroll callbacks do not treat them
    /// as manual user scroll-aways.
    pub programmatic_scroll_guard: bool,
}

impl PromptScrubState {
    pub fn is_peeking(&self) -> bool {
        self.active.is_some()
    }

    pub fn active_for_thread(&self, thread_id: &str) -> Option<&ActivePromptScrub> {
        self.active.as_ref().filter(|s| s.thread_id == thread_id)
    }

    pub fn bookmark_for_thread(&self, thread_id: &str) -> Option<&ReturnOriginBookmark> {
        self.bookmark.as_ref().filter(|b| b.thread_id == thread_id)
    }

    /// Resets all scrub and bookmark state cleanly (called on thread switch / thread clear).
    pub fn reset(&mut self) -> bool {
        let changed = self.active.is_some()
            || self.bookmark.is_some()
            || self.suppressed_until_leave
            || self.programmatic_scroll_guard;
        self.active = None;
        self.bookmark = None;
        self.suppressed_until_leave = false;
        self.programmatic_scroll_guard = false;
        changed
    }

    /// O(1) resting-state fast-path check called before anchor lookup (`WO-178`).
    ///
    /// Returns `true` when pointer handling can safely return early without entering Scrub-Peek:
    /// - Always returns `false` while actively peeking so forgiving-zone tracking and exit run.
    /// - While resting, clears `suppressed_until_leave` once the pointer leaves the right-edge
    ///   200 DIP forgiving zone (and rail hot zone), and returns `true` unless the pointer is
    ///   unsuppressed and inside the right-edge rail entry hot zone.
    pub fn should_skip_resting_pointer_move(
        &mut self,
        vp: ViewportRect,
        rail_right_inset: f32,
        pointer_x: f32,
        pointer_y: f32,
    ) -> bool {
        if self.is_peeking() {
            return false;
        }
        let in_forgiving = is_in_scrub_forgiving_zone(vp, pointer_x, pointer_y);
        let in_rail_entry = is_in_scrub_rail_entry_zone(vp, rail_right_inset, pointer_x, pointer_y);
        if !in_forgiving && !in_rail_entry {
            self.suppressed_until_leave = false;
            return true;
        }
        self.suppressed_until_leave || !in_rail_entry
    }

    /// Advances the Scrub-Peek state machine for one window-space pointer coordinate (`WO-174` / `WO-178`).
    #[allow(clippy::too_many_arguments)]
    pub fn on_pointer_move(
        &mut self,
        thread_id: &str,
        vp: ViewportRect,
        rail_right_inset: f32,
        pointer_x: f32,
        pointer_y: f32,
        anchors: &[ThreadPromptAnchor],
        is_loaded_fn: impl Fn(&ThreadPromptAnchor) -> bool,
        capture_origin_fn: impl FnOnce() -> ScrubOriginSnapshot,
    ) -> ScrubMoveOutcome {
        if anchors.is_empty() || !vp.is_valid() {
            self.suppressed_until_leave = false;
            if let Some(scrub) = self.active.take() {
                return ScrubMoveOutcome::ExitedAndRestore(scrub.origin);
            }
            return ScrubMoveOutcome::Noop;
        }

        // Clean stale cross-thread scrub if thread changed underneath.
        if self
            .active
            .as_ref()
            .is_some_and(|s| s.thread_id != thread_id)
        {
            self.active = None;
            self.suppressed_until_leave = false;
        }

        let rail_top = vp.top + SCRUB_RAIL_VERTICAL_INSET;
        let rail_height = (vp.height - 2.0 * SCRUB_RAIL_VERTICAL_INSET).max(1.0);
        let local_rail_y = (pointer_y - rail_top).clamp(0.0, rail_height);
        let cursor_vp_y = (pointer_y - vp.top).clamp(0.0, vp.height);

        if let Some(scrub) = self.active.as_mut() {
            if !is_in_scrub_forgiving_zone(vp, pointer_x, pointer_y) {
                let origin = self.active.take().expect("checked is_some").origin;
                self.suppressed_until_leave = false;
                return ScrubMoveOutcome::ExitedAndRestore(origin);
            }
            let Some(next_ix) = scrub_anchor_index_for_y(
                anchors.len(),
                rail_height,
                local_rail_y,
                Some(scrub.target_anchor_index),
            ) else {
                return ScrubMoveOutcome::Noop;
            };
            let prev_y = scrub.cursor_vp_y;
            scrub.cursor_vp_y = cursor_vp_y;
            if next_ix != scrub.target_anchor_index {
                let anchor = &anchors[next_ix];
                let loaded = is_loaded_fn(anchor);
                scrub.target_anchor_index = next_ix;
                scrub.target_item_id = anchor.item_id.clone();
                scrub.target_item_seq = anchor.item_seq;
                scrub.target_loaded = loaded;
                scrub.alignment_settled = false;
                scrub.alignment_attempts = 0;
                return ScrubMoveOutcome::TargetChanged {
                    target_index: next_ix,
                    target_item_id: anchor.item_id.clone(),
                    target_loaded: loaded,
                };
            }
            if (cursor_vp_y - prev_y).abs() >= 1.5 {
                scrub.alignment_settled = false;
                scrub.alignment_attempts = 0;
                return ScrubMoveOutcome::CursorMoved;
            }
            return ScrubMoveOutcome::Noop;
        }

        // Currently resting: keep post-lock suppression active until the pointer leaves the
        // right-edge 200 DIP forgiving zone (or exits the transcript viewport), and only enter
        // Scrub-Peek when unsuppressed inside the right-edge rail hot zone (`WO-178`).
        if self.should_skip_resting_pointer_move(vp, rail_right_inset, pointer_x, pointer_y) {
            return ScrubMoveOutcome::Noop;
        }

        let Some(target_ix) =
            scrub_anchor_index_for_y(anchors.len(), rail_height, local_rail_y, None)
        else {
            return ScrubMoveOutcome::Noop;
        };

        let anchor = &anchors[target_ix];
        let loaded = is_loaded_fn(anchor);
        let origin = capture_origin_fn();
        self.active = Some(ActivePromptScrub {
            thread_id: thread_id.to_string(),
            origin,
            target_anchor_index: target_ix,
            target_item_id: anchor.item_id.clone(),
            target_item_seq: anchor.item_seq,
            target_loaded: loaded,
            cursor_vp_y,
            alignment_settled: false,
            alignment_attempts: 0,
        });
        ScrubMoveOutcome::Entered {
            target_index: target_ix,
            target_item_id: anchor.item_id.clone(),
            target_loaded: loaded,
        }
    }

    /// Steps the active scrub target up/down by `delta_steps` prompts (e.g. mouse wheel on rail).
    pub fn on_wheel_step(
        &mut self,
        delta_steps: isize,
        anchors: &[ThreadPromptAnchor],
        is_loaded_fn: impl Fn(&ThreadPromptAnchor) -> bool,
    ) -> Option<(usize, String, bool)> {
        if delta_steps == 0 || anchors.is_empty() {
            return None;
        }
        let scrub = self.active.as_mut()?;
        let next_ix = (scrub.target_anchor_index as isize + delta_steps)
            .clamp(0, (anchors.len() - 1) as isize) as usize;
        if next_ix == scrub.target_anchor_index {
            return None;
        }
        let anchor = &anchors[next_ix];
        let loaded = is_loaded_fn(anchor);
        scrub.target_anchor_index = next_ix;
        scrub.target_item_id = anchor.item_id.clone();
        scrub.target_item_seq = anchor.item_seq;
        scrub.target_loaded = loaded;
        scrub.alignment_settled = false;
        scrub.alignment_attempts = 0;
        Some((next_ix, anchor.item_id.clone(), loaded))
    }

    /// Locks onto the currently peeked target turn, records the `↩ 原处` bookmark (`WO-174`),
    /// and suppresses re-entering Scrub-Peek until the pointer leaves the right-edge 200 DIP
    /// forgiving zone (`WO-178`).
    pub fn commit_lock(&mut self) -> Option<ScrubLockOutcome> {
        let scrub = self.active.take()?;
        self.suppressed_until_leave = true;
        self.bookmark = Some(ReturnOriginBookmark {
            thread_id: scrub.thread_id,
            origin: scrub.origin,
            locked_item_id: scrub.target_item_id.clone(),
            locked_scroll_item_ix: None,
            locked_scroll_offset_px: 0.0,
        });
        Some(ScrubLockOutcome {
            anchor_index: scrub.target_anchor_index,
            item_id: scrub.target_item_id,
            item_seq: scrub.target_item_seq,
            loaded: scrub.target_loaded,
        })
    }

    /// Captures the settled scroll offset immediately after locking so subsequent manual scrolling
    /// can detect scroll-away and auto-dismiss the `↩ 原处` pill.
    pub fn record_locked_scroll_position(&mut self, item_ix: usize, offset_px: f32) {
        if let Some(bm) = self.bookmark.as_mut() {
            bm.locked_scroll_item_ix = Some(item_ix);
            bm.locked_scroll_offset_px = offset_px;
        }
    }

    /// Consumes the `↩ 原处` bookmark and returns the pre-scrub origin snapshot to restore.
    pub fn return_to_origin(&mut self) -> Option<ScrubOriginSnapshot> {
        self.active = None;
        self.suppressed_until_leave = false;
        self.bookmark.take().map(|bm| bm.origin)
    }

    /// Auto-dismisses the `↩ 原处` bookmark when the user manually scrolls away from the locked
    /// position (`WO-174`). Returns `true` if a visible bookmark was dismissed.
    pub fn on_manual_scroll(&mut self, current_item_ix: usize, current_offset_px: f32) -> bool {
        if self.active.is_some() || self.programmatic_scroll_guard {
            return false;
        }
        let Some(bm) = self.bookmark.as_ref() else {
            return false;
        };
        let scrolled_away = match bm.locked_scroll_item_ix {
            Some(locked_ix) => {
                locked_ix != current_item_ix
                    || (current_offset_px - bm.locked_scroll_offset_px).abs()
                        >= SCRUB_MANUAL_SCROLL_DISMISS_PX
            }
            None => true,
        };
        if scrolled_away {
            self.bookmark = None;
            true
        } else {
            false
        }
    }

    /// Immediately cancels active Scrub-Peek on `Esc` and returns the pre-scrub origin to restore.
    pub fn cancel_escape(&mut self) -> Option<ScrubOriginSnapshot> {
        let origin = self.active.take().map(|s| s.origin)?;
        self.suppressed_until_leave = false;
        Some(origin)
    }

    /// Cancels active Scrub-Peek and clears post-lock suppression when pointer leaves the
    /// transcript viewport / window.
    pub fn on_viewport_leave(&mut self) -> Option<ScrubOriginSnapshot> {
        self.suppressed_until_leave = false;
        self.active.take().map(|s| s.origin)
    }
}

/// Returns `true` if `anchor` is currently loaded in `thread`'s resident transcript window.
pub fn is_prompt_anchor_loaded(anchor: &ThreadPromptAnchor, thread: &ThreadSummary) -> bool {
    if thread
        .transcript
        .iter()
        .any(|item| item.id() == anchor.item_id)
    {
        return true;
    }
    if let Some(earliest) = thread.earliest_loaded_seq {
        return anchor.item_seq >= earliest;
    }
    thread.archived_history_pages.is_empty() && !thread.has_older_history
}

/// Returns the index of the first loaded anchor strictly when at least one unloaded anchor precedes
/// it (`idx > 0`). Older marks remain navigable via the history loader.
pub fn first_loaded_anchor_index(
    anchors: &[ThreadPromptAnchor],
    thread: &ThreadSummary,
) -> Option<usize> {
    let first_loaded = if let Some(seq) = thread.earliest_loaded_seq {
        let pos = anchors.partition_point(|anchor| anchor.item_seq < seq);
        (pos < anchors.len()).then_some(pos)?
    } else {
        anchors
            .iter()
            .position(|anchor| is_prompt_anchor_loaded(anchor, thread))?
    };
    (first_loaded > 0).then_some(first_loaded)
}

/// Resolves the single authoritative [`PromptAnchorTickState`] for one anchor tick.
pub fn resolve_prompt_anchor_tick_state(
    anchor: &ThreadPromptAnchor,
    is_loaded: bool,
    active_anchor_id: Option<&str>,
    pending_jump_item_id: Option<&str>,
) -> PromptAnchorTickState {
    if pending_jump_item_id == Some(anchor.item_id.as_str()) {
        PromptAnchorTickState::LoadingTarget
    } else if active_anchor_id == Some(anchor.item_id.as_str()) && is_loaded {
        PromptAnchorTickState::Active
    } else if is_loaded {
        PromptAnchorTickState::Loaded
    } else {
        PromptAnchorTickState::Unloaded
    }
}

/// Computes which prompt anchor corresponds to the current virtual-list scroll position (`WO-028`).
pub fn compute_active_prompt_anchor_id(
    anchors: &[ThreadPromptAnchor],
    transcript: &[TranscriptItem],
    top_transcript_index: Option<usize>,
    is_at_bottom: bool,
) -> Option<String> {
    if anchors.is_empty() || transcript.is_empty() {
        return None;
    }

    let mut first_loaded_id: Option<&str> = None;
    let mut last_loaded_id: Option<&str> = None;
    let mut latest_at_or_before_top: Option<&str> = None;
    let top_ix = top_transcript_index.unwrap_or(0);

    if anchors.len().saturating_mul(transcript.len()) > 256 {
        let mut first_pos_by_id: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(transcript.len());
        for (idx, item) in transcript.iter().enumerate() {
            first_pos_by_id.entry(item.id()).or_insert(idx);
        }
        for anchor in anchors {
            if let Some(&raw_ix) = first_pos_by_id.get(anchor.item_id.as_str()) {
                if first_loaded_id.is_none() {
                    first_loaded_id = Some(anchor.item_id.as_str());
                }
                last_loaded_id = Some(anchor.item_id.as_str());
                if raw_ix <= top_ix {
                    latest_at_or_before_top = Some(anchor.item_id.as_str());
                }
            }
        }
    } else {
        for anchor in anchors {
            if let Some(raw_ix) = transcript
                .iter()
                .position(|item| item.id() == anchor.item_id)
            {
                if first_loaded_id.is_none() {
                    first_loaded_id = Some(anchor.item_id.as_str());
                }
                last_loaded_id = Some(anchor.item_id.as_str());
                if raw_ix <= top_ix {
                    latest_at_or_before_top = Some(anchor.item_id.as_str());
                }
            }
        }
    }

    if is_at_bottom {
        return last_loaded_id.map(str::to_string);
    }

    latest_at_or_before_top
        .or(first_loaded_id)
        .map(str::to_string)
}

/// O(1) (at bottom) / O(log A) (scrolled) active prompt anchor lookup backed by pre-indexed
/// `(raw_ix, anchor_ix)` positions built lazily when the prompt anchor cache rebuilds (`WO-183`).
pub fn compute_active_prompt_anchor_id_indexed(
    anchors: &[ThreadPromptAnchor],
    loaded_positions: &[(usize, usize)],
    loaded_positions_monotonic: bool,
    top_transcript_index: Option<usize>,
    is_at_bottom: bool,
) -> Option<String> {
    if anchors.is_empty() || loaded_positions.is_empty() {
        return None;
    }
    if is_at_bottom {
        let &(_, last_anchor_ix) = loaded_positions.last()?;
        return anchors.get(last_anchor_ix).map(|a| a.item_id.clone());
    }
    let top_ix = top_transcript_index.unwrap_or(0);
    if loaded_positions_monotonic {
        let pos = loaded_positions.partition_point(|&(raw_ix, _)| raw_ix <= top_ix);
        let &(_, chosen_anchor_ix) = if pos > 0 {
            &loaded_positions[pos - 1]
        } else {
            &loaded_positions[0]
        };
        return anchors.get(chosen_anchor_ix).map(|a| a.item_id.clone());
    }
    let mut latest: Option<usize> = None;
    for &(raw_ix, anchor_ix) in loaded_positions {
        if raw_ix <= top_ix {
            latest = Some(anchor_ix);
        }
    }
    let chosen = latest.unwrap_or(loaded_positions[0].1);
    anchors.get(chosen).map(|a| a.item_id.clone())
}

/// Geometry of a single tick row inside the vertically centered compact cluster (`WO-060`).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactTickSlot {
    pub anchor_index: usize,
    pub row_top: f32,
    pub row_height: f32,
    pub center_y: f32,
}

/// Complete compact cluster layout plan for one render pass (`WO-060`).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactRailLayout {
    pub visible_range: Range<usize>,
    pub cluster_top: f32,
    pub cluster_height: f32,
    pub has_more_above: bool,
    pub has_more_below: bool,
    pub slots: Vec<CompactTickSlot>,
}

/// Retained `WO-060` clustered rail layout calculation.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn compute_compact_rail_layout(
    total_anchors: usize,
    available_height: f32,
    focus_index: Option<usize>,
) -> CompactRailLayout {
    let avail = if available_height.is_finite() {
        available_height.max(0.0)
    } else {
        0.0
    };
    if total_anchors == 0 || avail <= 0.0 {
        return CompactRailLayout {
            visible_range: 0..0,
            cluster_top: 0.0,
            cluster_height: 0.0,
            has_more_above: false,
            has_more_below: false,
            slots: Vec::new(),
        };
    }

    let (pitch, max_by_height) = if avail < TICK_PITCH_DEFAULT {
        (avail.max(1.0), 1usize)
    } else {
        let safe_h = (avail - CLUSTER_VERTICAL_MARGIN)
            .max(TICK_PITCH_DEFAULT)
            .min(avail);
        (
            TICK_PITCH_DEFAULT,
            ((safe_h / TICK_PITCH_DEFAULT).floor() as usize).max(1),
        )
    };
    let max_visible = max_by_height.min(MAX_VISIBLE_TICKS).max(1);
    let visible_count = total_anchors.min(max_visible);

    let start = if total_anchors <= visible_count {
        0
    } else {
        let center = focus_index
            .unwrap_or_else(|| total_anchors.saturating_sub(1))
            .min(total_anchors - 1);
        let half = visible_count / 2;
        center
            .saturating_sub(half)
            .min(total_anchors - visible_count)
    };
    let end = start + visible_count;

    let cluster_height = (visible_count as f32 * pitch).min(avail);
    let cluster_top = ((avail - cluster_height) * 0.5).max(0.0);

    let slots = (start..end)
        .enumerate()
        .map(|(slot_ix, anchor_index)| {
            let row_top = cluster_top + slot_ix as f32 * pitch;
            CompactTickSlot {
                anchor_index,
                row_top,
                row_height: pitch,
                center_y: row_top + pitch * 0.5,
            }
        })
        .collect();

    CompactRailLayout {
        visible_range: start..end,
        cluster_top,
        cluster_height,
        has_more_above: start > 0,
        has_more_below: end < total_anchors,
        slots,
    }
}

/// Pure declarative target geometry and color emphasis for one tick (`WO-060`).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WaveTickMetrics {
    pub width: f32,
    pub thickness: f32,
    pub accent_mix: f32,
    pub opacity: f32,
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn compute_wave_tick_metrics(
    index: usize,
    hovered_index: Option<usize>,
    state: PromptAnchorTickState,
) -> WaveTickMetrics {
    let is_active = state == PromptAnchorTickState::Active;
    let is_loading = state == PromptAnchorTickState::LoadingTarget;
    let is_unloaded = state == PromptAnchorTickState::Unloaded;

    if let Some(hovered) = hovered_index {
        match index.abs_diff(hovered) {
            0 => WaveTickMetrics {
                width: TICK_WIDTH_WAVE_0,
                thickness: TICK_THICKNESS_EMPHASIS,
                accent_mix: 1.0,
                opacity: 0.98,
            },
            1 => WaveTickMetrics {
                width: TICK_WIDTH_WAVE_1,
                thickness: if is_active || is_loading {
                    TICK_THICKNESS_EMPHASIS
                } else {
                    TICK_THICKNESS_REST
                },
                accent_mix: if is_loading { 0.85 } else { 0.55 },
                opacity: 0.82,
            },
            2 => WaveTickMetrics {
                width: TICK_WIDTH_WAVE_2,
                thickness: if is_active || is_loading {
                    TICK_THICKNESS_EMPHASIS
                } else {
                    TICK_THICKNESS_REST
                },
                accent_mix: if is_loading { 0.85 } else { 0.30 },
                opacity: 0.66,
            },
            _ => {
                if is_loading {
                    WaveTickMetrics {
                        width: TICK_WIDTH_ACTIVE_REST,
                        thickness: TICK_THICKNESS_EMPHASIS,
                        accent_mix: 1.0,
                        opacity: 0.88,
                    }
                } else if is_active {
                    WaveTickMetrics {
                        width: TICK_WIDTH_ACTIVE_REST,
                        thickness: TICK_THICKNESS_EMPHASIS,
                        accent_mix: 1.0,
                        opacity: 0.84,
                    }
                } else {
                    WaveTickMetrics {
                        width: TICK_WIDTH_REST,
                        thickness: TICK_THICKNESS_REST,
                        accent_mix: 0.0,
                        opacity: if is_unloaded { 0.30 } else { 0.44 },
                    }
                }
            }
        }
    } else if is_loading {
        WaveTickMetrics {
            width: TICK_WIDTH_ACTIVE_REST,
            thickness: TICK_THICKNESS_EMPHASIS,
            accent_mix: 1.0,
            opacity: 0.90,
        }
    } else if is_active {
        WaveTickMetrics {
            width: TICK_WIDTH_ACTIVE_REST,
            thickness: TICK_THICKNESS_EMPHASIS,
            accent_mix: 1.0,
            opacity: 0.88,
        }
    } else {
        WaveTickMetrics {
            width: TICK_WIDTH_REST,
            thickness: TICK_THICKNESS_REST,
            accent_mix: 0.0,
            opacity: if is_unloaded { 0.32 } else { 0.48 },
        }
    }
}

/// Linearly interpolates RGB from `base` toward `accent` by `accent_ratio` and applies
/// `target_alpha`, returning the resulting [`Hsla`].
pub(crate) fn mix_hsla(base: Hsla, accent: Hsla, accent_ratio: f32, target_alpha: f32) -> Hsla {
    let t = accent_ratio.clamp(0.0, 1.0);
    let b = Rgba::from(base);
    let a = Rgba::from(accent);
    Hsla::from(Rgba {
        r: b.r + (a.r - b.r) * t,
        g: b.g + (a.g - b.g) * t,
        b: b.b + (a.b - b.b) * t,
        a: target_alpha.clamp(0.0, 1.0),
    })
}

/// Clamps the floating preview card's `top` coordinate (DIP) so neither its top nor bottom edge
/// overflows the conversation stream viewport (`[margin, viewport_height - card_height - margin]`).
pub fn clamp_preview_card_top(
    tick_center_y: f32,
    card_height: f32,
    viewport_height: f32,
    margin: f32,
) -> f32 {
    let safe_margin = margin.max(0.0);
    let min_top = safe_margin;
    let max_top = (viewport_height - card_height - safe_margin).max(min_top);
    let desired = tick_center_y - card_height * 0.5;
    desired.clamp(min_top, max_top)
}

pub struct PromptAnchorRailProps<'a> {
    pub thread: &'a ThreadSummary,
    pub anchors: &'a [ThreadPromptAnchor],
    /// Optional pre-indexed `anchor_ix -> Option<raw_transcript_ix>` avoiding O(64 * N) scans per
    /// render frame on ultra-long threads (`WO-183`).
    pub anchor_raw_indices: Option<&'a [Option<usize>]>,
    pub active_anchor_id: Option<&'a str>,
    pub pending_jump_item_id: Option<&'a str>,
    pub scrub_state: &'a PromptScrubState,
    pub list_state: ListState,
    pub target_display_row_ix: Option<usize>,
    pub viewport_width: f32,
    pub main_width: f32,
    pub content_width: f32,
    pub transcript_viewport_height: f32,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Scheme C overlay bundle mounted on `workbench-thread-transcript-shell` (`WO-174`).
pub struct PromptScrubOverlays {
    pub beam_canvas: Option<AnyElement>,
    pub unloaded_preview: Option<AnyElement>,
    /// Strictly invisible fixed-200 DIP click/wheel catcher active ONLY while scrubbing (zero paint!).
    pub forgiving_catcher: Option<AnyElement>,
    pub top_badge: Option<AnyElement>,
    pub return_bookmark: Option<AnyElement>,
    pub rail: AnyElement,
}

fn select_rendered_minimap_indices(
    total: usize,
    active_ix: Option<usize>,
    target_ix: Option<usize>,
    loading_ix: Option<usize>,
) -> Vec<usize> {
    if total <= MAX_RENDERED_MINIMAP_MARKS {
        return (0..total).collect();
    }
    let mut indices = Vec::with_capacity(MAX_RENDERED_MINIMAP_MARKS + 3);
    let denom = (MAX_RENDERED_MINIMAP_MARKS - 1).max(1) as f32;
    let last = (total - 1) as f32;
    for slot in 0..MAX_RENDERED_MINIMAP_MARKS {
        let idx = ((slot as f32 / denom) * last).round() as usize;
        if indices.last().copied() != Some(idx) {
            indices.push(idx);
        }
    }
    for pinned in [active_ix, target_ix, loading_ix].into_iter().flatten() {
        if pinned < total && !indices.contains(&pinned) {
            indices.push(pinned);
        }
    }
    indices.sort_unstable();
    indices
}

fn render_minimap_glyph(
    kind: PromptAnchorGlyphKind,
    summary_len: usize,
    is_target: bool,
    tick_state: PromptAnchorTickState,
    theme: &GpuiTheme,
) -> AnyElement {
    let is_active = tick_state == PromptAnchorTickState::Active;
    let is_loading = tick_state == PromptAnchorTickState::LoadingTarget;
    let is_loaded = tick_state != PromptAnchorTickState::Unloaded;
    let base_alpha = if is_target {
        0.98
    } else if is_loading || is_active {
        0.92
    } else if is_loaded {
        0.62
    } else {
        0.34
    };

    match kind {
        PromptAnchorGlyphKind::Image => {
            let color = if is_target {
                theme.brand
            } else {
                theme.signal_running
            };
            div()
                .flex_shrink_0()
                .w(px(if is_target { 16. } else { 13. }))
                .h(px(if is_target { 8. } else { 6. }))
                .rounded(px(2.))
                .bg(color.opacity(if is_target { 0.32 } else { 0.18 }))
                .border_1()
                .border_color(color.opacity(base_alpha))
                .into_any_element()
        }
        PromptAnchorGlyphKind::Annotation => {
            let color = if is_target {
                theme.brand
            } else {
                theme.caution
            };
            let sz = if is_target { 7. } else { 5.5 };
            div()
                .flex_shrink_0()
                .size(px(sz))
                .rounded_full()
                .bg(color.opacity(base_alpha))
                .into_any_element()
        }
        PromptAnchorGlyphKind::File => {
            let color = theme.brand;
            div()
                .flex_shrink_0()
                .w(px(if is_target { 9. } else { 7. }))
                .h(px(if is_target { 10. } else { 8. }))
                .rounded(px(2.))
                .border_1()
                .border_color(color.opacity(base_alpha))
                .bg(color.opacity(if is_target { 0.20 } else { 0.08 }))
                .into_any_element()
        }
        PromptAnchorGlyphKind::Skill => {
            let skill = theme.inline_skill_token_colors();
            div()
                .flex_shrink_0()
                .w(px(if is_target { 16. } else { 13. }))
                .h(px(if is_target { 7. } else { 5.5 }))
                .rounded_full()
                .bg(skill.bg)
                .border_1()
                .border_color(skill.fg.opacity(base_alpha))
                .into_any_element()
        }
        PromptAnchorGlyphKind::Text => {
            let bar_w = if is_target {
                22.0
            } else if is_active || is_loading {
                16.0
            } else {
                (8.0 + (summary_len as f32 * 0.12)).clamp(8.0, 16.0)
            };
            let accent = if is_loading {
                theme.signal_running
            } else {
                theme.brand
            };
            let mix = if is_target || is_active || is_loading {
                1.0
            } else {
                0.0
            };
            let color = mix_hsla(theme.text_faint, accent, mix, base_alpha);
            div()
                .flex_shrink_0()
                .w(px(bar_w))
                .h(px(if is_target || is_active || is_loading {
                    2.5
                } else {
                    2.0
                }))
                .rounded_full()
                .bg(color)
                .into_any_element()
        }
    }
}

/// Renders the Scheme C right-edge live scrub rail plus active overlays (`WO-174`):
/// - Fine dashed cubic-Bezier beam connecting rail cursor Y to target bubble right edge
/// - Same-height Wish Slip preview card when scrubbing an unloaded early-history turn
/// - Strictly invisible fixed-200 DIP forgiving click/wheel catcher while peeking (zero paint!)
/// - Minimal top status pill during peeking
/// - Lightweight `↩ 原处` floating bookmark button after click-to-lock
pub fn render_prompt_scrub_overlays(
    props: PromptAnchorRailProps<'_>,
    _window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> Option<PromptScrubOverlays> {
    if !should_show_prompt_anchor_rail(props.anchors.len(), props.viewport_width, props.main_width)
    {
        return None;
    }

    let theme = cx.global::<GpuiTheme>().clone();
    let total = props.anchors.len();
    let right_inset = rail_right(props.main_width, props.content_width);
    let vp_h = props.transcript_viewport_height.max(120.0);
    let rail_h = (vp_h - 2.0 * SCRUB_RAIL_VERTICAL_INSET).max(SCRUB_RAIL_WIDTH);
    let band_h = rail_h / total as f32;

    let active_scrub = props.scrub_state.active_for_thread(&props.thread.id);
    let active_bookmark = props.scrub_state.bookmark_for_thread(&props.thread.id);
    let is_peeking = active_scrub.is_some();

    let first_loaded = if let Some(seq) = props.thread.earliest_loaded_seq {
        let pos = props.anchors.partition_point(|anchor| anchor.item_seq < seq);
        if pos < total { pos } else { total }
    } else if let Some(raw_indices) = props.anchor_raw_indices {
        if props.thread.archived_history_pages.is_empty() && !props.thread.has_older_history {
            0
        } else {
            raw_indices
                .iter()
                .position(Option::is_some)
                .unwrap_or(total)
        }
    } else {
        first_loaded_anchor_index(props.anchors, props.thread).unwrap_or_else(|| {
            if is_prompt_anchor_loaded(&props.anchors[0], props.thread) {
                0
            } else {
                total
            }
        })
    };

    let active_ix = props
        .active_anchor_id
        .and_then(|id| props.anchors.iter().position(|a| a.item_id == id));
    let loading_ix = props
        .pending_jump_item_id
        .and_then(|id| props.anchors.iter().position(|a| a.item_id == id));
    let target_ix = active_scrub.map(|s| s.target_anchor_index.min(total - 1));

    // Pending interaction marker on its owning user turn (skip full transcript scan when idle;
    // also honor `NeedsAttention` for pure in-memory / optimistic interaction paths, `WO-183` R-1).
    let pending_ix = (props.thread.has_pending_interactions()
        || props.thread.state == workbench_core::model::ThreadRunState::NeedsAttention)
        .then(|| {
            props
                .thread
                .transcript
                .iter()
                .enumerate()
                .rev()
                .find_map(|(ix, item)| match item {
                    TranscriptItem::Interaction { card, .. } if card.is_pending() => Some(ix),
                    _ => None,
                })
                .and_then(|ix| {
                    props.thread.transcript[..ix]
                        .iter()
                        .rev()
                        .find_map(|item| match item {
                            TranscriptItem::UserMessage { id, .. } => {
                                props.anchors.iter().position(|a| a.item_id == *id)
                            }
                            _ => None,
                        })
                })
        })
        .flatten();

    let rendered_indices = select_rendered_minimap_indices(total, active_ix, target_ix, loading_ix);

    // 1. Right-edge equalized minimap rail (38 DIP wide hot zone).
    let rail_shell = props.shell.clone();
    let wheel_shell = props.shell.clone();
    let mut rail = div()
        .id("prompt-scrub-rail")
        .absolute()
        .right(px(right_inset))
        .top(px(SCRUB_RAIL_VERTICAL_INSET))
        .bottom(px(SCRUB_RAIL_VERTICAL_INSET))
        .w(px(SCRUB_RAIL_WIDTH))
        .rounded(px(8.))
        .cursor_pointer()
        .when(is_peeking, |el| el.bg(theme.line_subtle))
        .hover(|s| s.bg(theme.line_subtle))
        .on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                gpui_base::GlobalState::suppress_text_selection(cx);
                let pos = event.position;
                let _ = rail_shell.update(cx, |shell, cx| {
                    shell.on_prompt_scrub_click(pos, window, cx);
                });
            },
        )
        .on_scroll(move |event: &ScrollEvent, window, cx| {
            let delta_y: f32 = event.delta.pixel_delta(px(20.)).y.into();
            if delta_y.abs() > 0.5 {
                let step = if delta_y > 0.0 { -1 } else { 1 };
                let consumed = wheel_shell
                    .update(cx, |shell, cx| {
                        shell.on_prompt_scrub_wheel(step, window, cx)
                    })
                    .unwrap_or(false);
                if consumed {
                    cx.stop_propagation();
                }
            }
        });

    // Subtle viewport frame indicator around the current active anchor band.
    if let Some(vp_ix) = active_ix {
        let vp_top = (vp_ix as f32 * band_h).clamp(0.0, (rail_h - 10.0).max(0.0));
        let vp_frame_h = band_h.clamp(10.0, 28.0).min((rail_h - vp_top).max(6.0));
        rail = rail.child(
            div()
                .absolute()
                .left(px(2.))
                .right(px(2.))
                .top(px(vp_top))
                .h(px(vp_frame_h))
                .rounded(px(5.))
                .border_1()
                .border_color(theme.line_strong)
                .bg(theme.line_subtle),
        );
    }

    // Origin notch on the rail while scrubbing so user can see where they started.
    if let Some(scrub) = active_scrub
        && let Some(orig_ix) = scrub.origin.origin_anchor_index
        && orig_ix < total
    {
        let orig_y = ((orig_ix as f32 + 0.5) * band_h).clamp(3.0, (rail_h - 3.0).max(3.0));
        rail = rail.child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(orig_y - 3.))
                .w(px(3.))
                .h(px(6.))
                .rounded_r(px(2.))
                .bg(theme.brand.opacity(0.65)),
        );
    }

    // Minimap turn marks.
    for anchor_ix in rendered_indices {
        let anchor = &props.anchors[anchor_ix];
        let is_loaded = anchor_ix >= first_loaded;
        let loaded_item = if is_loaded {
            if let Some(raw_indices) = props.anchor_raw_indices {
                raw_indices
                    .get(anchor_ix)
                    .copied()
                    .flatten()
                    .and_then(|raw_ix| props.thread.transcript.get(raw_ix))
            } else {
                props
                    .thread
                    .transcript
                    .iter()
                    .find(|item| item.id() == anchor.item_id)
            }
        } else {
            None
        };
        let glyph_kind = classify_prompt_anchor_glyph(anchor, loaded_item);
        let tick_state = resolve_prompt_anchor_tick_state(
            anchor,
            is_loaded,
            props.active_anchor_id,
            props.pending_jump_item_id,
        );
        let is_target = target_ix == Some(anchor_ix);
        let has_pending = pending_ix == Some(anchor_ix);

        let row_top = anchor_ix as f32 * band_h;
        let row_h = band_h.max(6.0).min((rail_h - row_top).max(4.0));
        let glyph = render_minimap_glyph(
            glyph_kind,
            anchor.prompt_preview.chars().count(),
            is_target,
            tick_state,
            &theme,
        );

        rail = rail.child(
            div()
                .absolute()
                .left(px(2.))
                .right(px(2.))
                .top(px(row_top))
                .h(px(row_h))
                .px(px(5.))
                .rounded(px(4.))
                .when(is_target, |el| el.bg(theme.accent_soft))
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(3.))
                .when(has_pending, |el| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .size(px(4.))
                            .rounded_full()
                            .bg(theme.caution),
                    )
                })
                .child(glyph),
        );
    }

    // Crisp horizontal brand cursor hairline inside the rail while scrubbing.
    if let Some(scrub) = active_scrub {
        let local_y = (scrub.cursor_vp_y - SCRUB_RAIL_VERTICAL_INSET).clamp(1.0, (rail_h - 2.0).max(1.0));
        rail = rail.child(
            div()
                .absolute()
                .left(px(1.))
                .right(px(1.))
                .top(px(local_y))
                .h(px(1.5))
                .rounded_full()
                .bg(theme.brand.opacity(0.92)),
        );
    }

    // 2. Unloaded early-history same-height preview Wish Slip card (when scrubbing unloaded turn).
    let mut unloaded_card_center_vp_y: Option<f32> = None;
    let unloaded_preview = active_scrub.and_then(|scrub| {
        if scrub.target_loaded {
            return None;
        }
        let anchor = props.anchors.get(scrub.target_anchor_index)?;
        let summary = resolve_prompt_anchor_summary(anchor, None);
        let glyph_kind = classify_prompt_anchor_glyph(anchor, None);
        let card_h = UNLOADED_CARD_ESTIMATED_HEIGHT.min((vp_h - 24.0).max(72.0));
        let card_top = clamp_preview_card_top(
            scrub.cursor_vp_y,
            card_h,
            vp_h,
            SCRUB_TARGET_TOP_MARGIN.max(PROMPT_RAIL_PREVIEW_MARGIN),
        );
        unloaded_card_center_vp_y = Some(card_top + card_h * 0.5);

        let slip = theme.wish_slip_colors();
        let lane_w = (props.main_width - 64.0).clamp(240.0, props.content_width);
        let card_w = UNLOADED_CARD_WIDTH.min((lane_w - 16.0).max(220.0));
        let lane_right_offset = ((props.main_width - lane_w) * 0.5)
            .max(right_inset + SCRUB_RAIL_WIDTH + 16.0);
        let kind_badge = match glyph_kind {
            PromptAnchorGlyphKind::Image => Some(("截图", theme.signal_running, theme.signal_running.opacity(0.14))),
            PromptAnchorGlyphKind::Annotation => Some(("批注", theme.caution, theme.caution.opacity(0.14))),
            PromptAnchorGlyphKind::File => Some(("附件", theme.brand, theme.accent_soft)),
            PromptAnchorGlyphKind::Skill => {
                let sk = theme.inline_skill_token_colors();
                Some(("Skill", sk.fg, sk.bg))
            }
            PromptAnchorGlyphKind::Text => None,
        };
        let click_shell = props.shell.clone();

        Some(
            div()
                .id(("prompt-scrub-unloaded-preview", scrub.target_anchor_index))
                .absolute()
                .top(px(card_top))
                .right(px(lane_right_offset))
                .w(px(card_w))
                .px(px(16.))
                .py(px(12.))
                .rounded_tl(px(12.))
                .rounded_tr(px(12.))
                .rounded_br(px(4.))
                .rounded_bl(px(12.))
                .bg(slip.bg)
                .border_1()
                .border_color(slip.border_focus)
                .shadow(theme.sh_floating.clone())
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap(px(6.))
                .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    cx.stop_propagation();
                    gpui_base::GlobalState::suppress_text_selection(cx);
                    let pos = event.position;
                    let _ = click_shell.update(cx, |shell, cx| {
                        shell.on_prompt_scrub_click(pos, window, cx);
                    });
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.))
                                .font_features(theme.tabular_nums())
                                .text_size(px(theme.typo.caption_size))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.brand)
                                        .child(format!("#{}", anchor.turn_index)),
                                )
                                .child(
                                    div()
                                        .text_color(theme.text_muted)
                                        .child(anchor.timestamp.clone()),
                                )
                                .when_some(kind_badge, |row, (label, fg, bg)| {
                                    row.child(
                                        div()
                                            .px(px(6.))
                                            .py(px(1.))
                                            .rounded(px(5.))
                                            .bg(bg)
                                            .text_size(px(theme.typo.caption_size))
                                            .text_color(fg)
                                            .child(label),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.caution)
                                .child(PromptAnchorTickState::Unloaded.badge_label()),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.typo.ui_sm_size))
                        .text_color(theme.text)
                        .line_height(px(21.))
                        .max_h(px(44.))
                        .overflow_hidden()
                        .child(summary),
                )
                .when_some(
                    anchor
                        .reply_preview
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    |col, reply| {
                        col.child(
                            div()
                                .pt(px(4.))
                                .border_t_1()
                                .border_color(slip.divider)
                                .text_size(px(theme.typo.caption_size))
                                .text_color(theme.text_muted)
                                .max_h(px(22.))
                                .overflow_hidden()
                                .child(reply.to_string()),
                        )
                    },
                )
                .into_any_element(),
        )
    });

    // 3. Restrained fine dashed connecting beam from rail cursor to target bubble right edge.
    let beam_canvas = active_scrub.map(|scrub| {
        let cursor_vp_y = scrub.cursor_vp_y;
        let target_loaded = scrub.target_loaded;
        let target_row_ix = props.target_display_row_ix;
        let list_state = props.list_state.clone();
        let content_w = props.content_width;
        let line_color = theme.brand.opacity(0.72);
        let dot_color = theme.brand.opacity(0.90);

        div()
            .absolute()
            .inset_0()
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds: Bounds<Pixels>, _, window: &mut Window, _| {
                        let vp_w = f32::from(bounds.size.width);
                        let vp_h = f32::from(bounds.size.height);
                        if vp_w <= 64.0 || vp_h <= 24.0 {
                            return;
                        }
                        let sx = f32::from(bounds.right()) - right_inset - SCRUB_RAIL_WIDTH - 2.0;
                        let sy = f32::from(bounds.top()) + cursor_vp_y.clamp(8.0, vp_h - 8.0);

                        let lane_w = (vp_w - 64.0).clamp(0.0, content_w);
                        let lane_right_x = if target_loaded {
                            f32::from(bounds.left()) + (vp_w + lane_w) * 0.5 + 5.0
                        } else {
                            let right_off = ((vp_w - lane_w) * 0.5)
                                .max(right_inset + SCRUB_RAIL_WIDTH + 16.0);
                            f32::from(bounds.right()) - right_off + 5.0
                        };

                        let target_center_y = if target_loaded {
                            target_row_ix
                                .and_then(|row_ix| list_state.bounds_for_item(row_ix))
                                .map(|b| {
                                    // Offset gently upward to center on the Wish Slip bubble body
                                    // (above the 24 DIP timestamp footer row).
                                    let top = f32::from(b.top());
                                    let h = f32::from(b.size.height);
                                    let bubble_mid = top + ((h - 24.0).max(24.0)) * 0.5;
                                    bubble_mid.clamp(
                                        f32::from(bounds.top()) + 12.0,
                                        f32::from(bounds.bottom()) - 12.0,
                                    )
                                })
                                .unwrap_or(sy)
                        } else {
                            f32::from(bounds.top())
                                + unloaded_card_center_vp_y.unwrap_or(cursor_vp_y)
                        };

                        let ex = lane_right_x.min(sx - 6.0);
                        if sx - ex < 8.0 {
                            return;
                        }
                        let ey = target_center_y;
                        let mx = (sx + ex) * 0.5;

                        let mut builder =
                            PathBuilder::stroke(px(1.4)).dash_array(&[px(3.0), px(4.0)]);
                        builder.move_to(point(px(sx), px(sy)));
                        builder.cubic_bezier_to(
                            point(px(ex), px(ey)),
                            point(px(mx), px(sy)),
                            point(px(mx), px(ey)),
                        );
                        if let Ok(path) = builder.build() {
                            window.paint_path(path, line_color);
                        }

                        window.paint_quad(
                            fill(
                                Bounds::new(
                                    point(px(ex - 3.0), px(ey - 3.0)),
                                    size(px(6.0), px(6.0)),
                                ),
                                dot_color,
                            )
                            .corner_radii(px(3.0)),
                        );
                    },
                )
                .size_full(),
            )
            .into_any_element()
    });

    // 4. Strictly INVISIBLE fixed-200 DIP forgiving click/wheel catcher while peeking (zero paint!).
    let forgiving_catcher = active_scrub.map(|_| {
        let click_shell = props.shell.clone();
        let wheel_shell_inner = props.shell.clone();
        let list_vp_w = f32::from(props.list_state.viewport_bounds().size.width);
        let effective_vp_w = if list_vp_w.is_finite() && list_vp_w > 0.0 {
            list_vp_w
        } else {
            props.main_width
        };
        let forgiving_w = scrub_forgiving_zone_width(effective_vp_w);
        div()
            .id("prompt-scrub-forgiving-catcher")
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(forgiving_w))
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    gpui_base::GlobalState::suppress_text_selection(cx);
                    let pos = event.position;
                    let _ = click_shell.update(cx, |shell, cx| {
                        shell.on_prompt_scrub_click(pos, window, cx);
                    });
                },
            )
            .on_scroll(move |event: &ScrollEvent, window, cx| {
                let delta_y: f32 = event.delta.pixel_delta(px(20.)).y.into();
                if delta_y.abs() > 0.5 {
                    let step = if delta_y > 0.0 { -1 } else { 1 };
                    let consumed = wheel_shell_inner
                        .update(cx, |shell, cx| {
                            shell.on_prompt_scrub_wheel(step, window, cx)
                        })
                        .unwrap_or(false);
                    if consumed {
                        cx.stop_propagation();
                    }
                }
            })
            .into_any_element()
    });

    // 5. Minimal top status pill while scrubbing.
    let top_badge = active_scrub.and_then(|scrub| {
        let anchor = props.anchors.get(scrub.target_anchor_index)?;
        let suffix = if scrub.target_loaded {
            "单击锁定 · Esc 取消"
        } else {
            "历史未加载 · 单击拉取 · Esc 取消"
        };
        Some(
            div()
                .absolute()
                .top(px(8.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .px(px(12.))
                        .py(px(4.))
                        .rounded_full()
                        .bg(theme.floating)
                        .border_1()
                        .border_color(theme.brand.opacity(0.38))
                        .shadow(theme.sh_floating.clone())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(theme.typo.caption_size))
                        .font_features(theme.tabular_nums())
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.brand)
                                .child("回溯预览"),
                        )
                        .child(
                            div()
                                .text_color(theme.text)
                                .child(format!("第 #{} / {} 问", anchor.turn_index, total)),
                        )
                        .child(
                            div()
                                .text_color(theme.text_muted)
                                .child(anchor.timestamp.clone()),
                        )
                        .child(div().text_color(theme.text_faint).child(suffix)),
                )
                .into_any_element(),
        )
    });

    // 6. Lightweight corner `↩ 原处` floating bookmark button after click-to-lock.
    let return_bookmark = (!is_peeking && active_bookmark.is_some()).then(|| {
        let return_shell = props.shell.clone();
        div()
            .id("btn-prompt-scrub-return-origin")
            .absolute()
            .bottom(px(12.))
            .right(px(right_inset + SCRUB_RAIL_WIDTH + 10.))
            .h(px(30.))
            .px(px(12.))
            .rounded_full()
            .bg(theme.floating)
            .border_1()
            .border_color(theme.brand.opacity(0.42))
            .shadow(theme.sh_floating.clone())
            .cursor_pointer()
            .hover(|s| s.bg(theme.accent_soft).border_color(theme.brand.opacity(0.72)))
            .active(|s| s.bg(theme.active))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(5.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                gpui_base::GlobalState::suppress_text_selection(cx);
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = return_shell.update(cx, |shell, cx| {
                    shell.return_to_prompt_scrub_origin(cx);
                });
            })
            .child(
                div()
                    .text_size(px(theme.typo.caption_size))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.brand)
                    .child("↩ 原处"),
            )
            .into_any_element()
    });

    Some(PromptScrubOverlays {
        beam_canvas,
        unloaded_preview,
        forgiving_catcher,
        top_badge,
        return_bookmark,
        rail: rail.into_any_element(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::rgb;
    use workbench_core::model::{
        DraftAnnotation, HarnessKind, ImageAttachment, ThreadReference, ThreadRunState,
        TurnMetrics, build_prompt_anchors_from_items,
    };

    fn make_anchor(seq: i64, id: &str, turn_index: usize) -> ThreadPromptAnchor {
        ThreadPromptAnchor {
            item_seq: seq,
            item_id: id.to_string(),
            turn_index,
            prompt_preview: format!("第 {turn_index} 轮提问"),
            reply_preview: Some(format!("第 {turn_index} 轮回复摘要")),
            timestamp: "10:00".to_string(),
        }
    }

    fn make_thread(
        transcript: Vec<TranscriptItem>,
        earliest_loaded_seq: Option<i64>,
        has_older_history: bool,
    ) -> ThreadSummary {
        ThreadSummary {
            id: "thr-rail-test".to_string(),
            workspace_id: "ws-1".to_string(),
            title: "标尺测试会话".to_string(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Idle,
            updated_label: "刚刚".to_string(),
            updated_at_ms: 0,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript,
            archived_history_pages: Vec::new(),
            total_transcript_items: 0,
            earliest_loaded_seq,
            latest_loaded_seq: None,
            has_older_history,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        }
    }

    fn sample_origin(was_at_bottom: bool, item_ix: usize, offset_px: f32) -> ScrubOriginSnapshot {
        ScrubOriginSnapshot {
            was_at_bottom,
            logical_item_ix: item_ix,
            logical_offset_px: offset_px,
            top_item_id: Some(format!("item-{item_ix}")),
            top_item_offset_px: offset_px,
            origin_anchor_index: Some(2),
        }
    }

    fn sample_image(file_name: Option<&str>, rel_path: &str) -> ImageAttachment {
        ImageAttachment {
            id: "img-1".into(),
            rel_path: rel_path.into(),
            mime_type: "image/png".into(),
            byte_len: 12_345,
            width: 800,
            height: 600,
            sha256: "abcdef0123456789abcdef0123456789".into(),
            file_name: file_name.map(str::to_string),
        }
    }

    #[test]
    fn wo174_invisible_forgiving_exit_boundaries() {
        // Transcript viewport: x in [200, 1100] (width = 900 => fixed right 200 DIP is [900, 1100]),
        // y in [100, 700] (height = 600).
        let vp = ViewportRect {
            left: 200.0,
            top: 100.0,
            width: 900.0,
            height: 600.0,
        };
        let rail_inset = 10.0;
        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
            make_anchor(7, "u-4", 4),
        ];

        // 1. Entry zone only matches the right-edge wide hot zone (~38px + inset).
        assert!(SCRUB_RAIL_WIDTH >= 32.0 && SCRUB_RAIL_WIDTH <= 44.0);
        assert!(is_in_scrub_rail_entry_zone(vp, rail_inset, 1075.0, 300.0));
        assert!(!is_in_scrub_rail_entry_zone(vp, rail_inset, 950.0, 300.0));

        let mut scrub = PromptScrubState::default();
        let origin = sample_origin(true, 10, 0.0);

        // Moving inside the 200 DIP forgiving zone before entering rail does NOT start scrubbing.
        let noop = scrub.on_pointer_move(
            "thr-1",
            vp,
            rail_inset,
            950.0,
            300.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert_eq!(noop, ScrubMoveOutcome::Noop);
        assert!(!scrub.is_peeking());

        // 2. Entering the right-edge rail immediately activates Scrub-Peek (zero delay).
        let entered = scrub.on_pointer_move(
            "thr-1",
            vp,
            rail_inset,
            1072.0,
            250.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert!(matches!(entered, ScrubMoveOutcome::Entered { .. }));
        assert!(scrub.is_peeking());

        // 3. Moving left off the rail, still inside right 200 DIP ([900, 1100]), KEEPS peeking!
        assert!(is_in_scrub_forgiving_zone(vp, 920.0, 350.0));
        assert!(is_in_scrub_forgiving_zone(vp, 900.0, 350.0));
        let kept = scrub.on_pointer_move(
            "thr-1",
            vp,
            rail_inset,
            901.0,
            400.0,
            &anchors,
            |_| true,
            || unreachable!("origin already captured"),
        );
        assert!(
            matches!(
                kept,
                ScrubMoveOutcome::TargetChanged { .. }
                    | ScrubMoveOutcome::CursorMoved
                    | ScrubMoveOutcome::Noop
            ),
            "expected peeking to stay active inside right 200 DIP, got {kept:?}"
        );
        assert!(scrub.is_peeking());

        // 4. Crossing left past the 200 DIP boundary (< 900) EXITS and restores original scroll!
        assert!(!is_in_scrub_forgiving_zone(vp, 899.5, 400.0));
        let exited_left = scrub.on_pointer_move(
            "thr-1",
            vp,
            rail_inset,
            899.0,
            400.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(exited_left, ScrubMoveOutcome::ExitedAndRestore(origin.clone()));
        assert!(!scrub.is_peeking());

        // 5. Exiting past right, top, or bottom edges also exits and restores original scroll!
        for (label, exit_x, exit_y) in [
            ("right", 1101.0, 300.0),
            ("top", 1072.0, 99.0),
            ("bottom", 1072.0, 701.0),
        ] {
            let reenter = scrub.on_pointer_move(
                "thr-1",
                vp,
                rail_inset,
                1072.0,
                300.0,
                &anchors,
                |_| true,
                || origin.clone(),
            );
            assert!(
                matches!(reenter, ScrubMoveOutcome::Entered { .. }),
                "re-entry failed before {label} exit test"
            );
            let exited = scrub.on_pointer_move(
                "thr-1",
                vp,
                rail_inset,
                exit_x,
                exit_y,
                &anchors,
                |_| true,
                || unreachable!(),
            );
            assert_eq!(
                exited,
                ScrubMoveOutcome::ExitedAndRestore(origin.clone()),
                "moving out of {label} edge must exit and restore origin"
            );
            assert!(!scrub.is_peeking());
        }
    }

    #[test]
    fn wo174_click_lock_and_return_origin_bookmark_state_machine() {
        let vp = ViewportRect {
            left: 100.0,
            top: 50.0,
            width: 900.0,
            height: 600.0,
        };
        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
        ];
        let origin = sample_origin(false, 42, 18.5);
        let mut scrub = PromptScrubState::default();

        // Enter Scrub-Peek near top -> target u-1.
        let entered = scrub.on_pointer_move(
            "thr-1",
            vp,
            10.0,
            975.0,
            90.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert_eq!(
            entered,
            ScrubMoveOutcome::Entered {
                target_index: 0,
                target_item_id: "u-1".into(),
                target_loaded: true,
            }
        );

        // Click to lock -> exits peeking, creates `↩ 原处` bookmark, suppresses re-peek until leave.
        let locked = scrub.commit_lock().expect("click in peeking must lock");
        assert_eq!(
            locked,
            ScrubLockOutcome {
                anchor_index: 0,
                item_id: "u-1".into(),
                item_seq: 1,
                loaded: true,
            }
        );
        assert!(!scrub.is_peeking());
        assert!(scrub.suppressed_until_leave);
        assert!(scrub.bookmark_for_thread("thr-1").is_some());
        scrub.record_locked_scroll_position(0, 12.0);

        // Moving inside the rail (both same band and another band) does NOT re-enter peeking
        // while suppressed_until_leave is active.
        let suppressed_same = scrub.on_pointer_move(
            "thr-1",
            vp,
            10.0,
            975.0,
            94.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(suppressed_same, ScrubMoveOutcome::Noop);
        assert!(!scrub.is_peeking());

        let suppressed_other = scrub.on_pointer_move(
            "thr-1",
            vp,
            10.0,
            975.0,
            520.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(suppressed_other, ScrubMoveOutcome::Noop);
        assert!(!scrub.is_peeking());
        assert!(scrub.suppressed_until_leave);

        // Clicking `↩ 原处` returns the exact pre-scrub origin and dismisses the bookmark.
        let returned = scrub.return_to_origin().expect("bookmark must return origin");
        assert_eq!(returned, origin);
        assert!(!scrub.suppressed_until_leave);
        assert!(scrub.bookmark_for_thread("thr-1").is_none());

        // Lock again and test auto-dismiss on manual scroll-away.
        let _ = scrub.on_pointer_move(
            "thr-1",
            vp,
            10.0,
            975.0,
            340.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        let _ = scrub.commit_lock().unwrap();
        scrub.record_locked_scroll_position(6, 10.0);

        // Tiny sub-threshold jitter does not dismiss bookmark.
        assert!(!scrub.on_manual_scroll(6, 20.0));
        assert!(scrub.bookmark_for_thread("thr-1").is_some());

        // Programmatic scroll guard protects bookmark from internal alignment callbacks.
        scrub.programmatic_scroll_guard = true;
        assert!(!scrub.on_manual_scroll(2, 0.0));
        assert!(scrub.bookmark_for_thread("thr-1").is_some());
        scrub.programmatic_scroll_guard = false;

        // Genuine manual scroll-away auto-dismisses the `↩ 原处` bookmark.
        assert!(scrub.on_manual_scroll(7, 10.0));
        assert!(scrub.bookmark_for_thread("thr-1").is_none());
    }

    #[test]
    fn wo178_fixed_200px_forgiving_boundary_wide_and_narrow_clamp() {
        assert_eq!(SCRUB_FORGIVING_WIDTH_PX, 200.0);

        // 1. Wide viewport (1200 DIP wide: x in [100, 1300]): forgiving zone is strictly right 200px
        //    ([1100, 1300]), NOT 1/3 (400px). 199px keeps peeking; 201px exits and restores!
        let wide_vp = ViewportRect {
            left: 100.0,
            top: 50.0,
            width: 1200.0,
            height: 700.0,
        };
        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
        ];
        let origin = sample_origin(true, 12, 0.0);
        assert_eq!(scrub_forgiving_zone_width(wide_vp.width), 200.0);
        assert!(is_in_scrub_forgiving_zone(wide_vp, 1101.0, 300.0)); // 199px from right
        assert!(is_in_scrub_forgiving_zone(wide_vp, 1100.0, 300.0)); // 200px boundary
        assert!(!is_in_scrub_forgiving_zone(wide_vp, 1099.0, 300.0)); // 201px from right

        let mut scrub = PromptScrubState::default();
        let entered = scrub.on_pointer_move(
            "thr-wide",
            wide_vp,
            10.0,
            1275.0,
            200.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert!(matches!(entered, ScrubMoveOutcome::Entered { .. }));

        // At 199px from right edge -> stays peeking.
        let kept_199 = scrub.on_pointer_move(
            "thr-wide",
            wide_vp,
            10.0,
            1101.0,
            400.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert!(matches!(
            kept_199,
            ScrubMoveOutcome::TargetChanged { .. }
                | ScrubMoveOutcome::CursorMoved
                | ScrubMoveOutcome::Noop
        ));
        assert!(scrub.is_peeking());

        // At 201px from right edge -> exits and restores origin.
        let exited_201 = scrub.on_pointer_move(
            "thr-wide",
            wide_vp,
            10.0,
            1099.0,
            400.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(exited_201, ScrubMoveOutcome::ExitedAndRestore(origin.clone()));
        assert!(!scrub.is_peeking());

        // 2. Narrow viewport (160 DIP wide < 200 DIP: x in [80, 240]): clamps cleanly to 160 DIP.
        let narrow_vp = ViewportRect {
            left: 80.0,
            top: 40.0,
            width: 160.0,
            height: 500.0,
        };
        assert_eq!(scrub_forgiving_zone_width(narrow_vp.width), 160.0);
        assert!(is_in_scrub_forgiving_zone(narrow_vp, 80.0, 200.0));
        assert!(is_in_scrub_forgiving_zone(narrow_vp, 150.0, 200.0));
        assert!(is_in_scrub_forgiving_zone(narrow_vp, 240.0, 200.0));
        assert!(!is_in_scrub_forgiving_zone(narrow_vp, 79.5, 200.0));
        assert!(!is_in_scrub_forgiving_zone(narrow_vp, 240.5, 200.0));

        let entered_narrow = scrub.on_pointer_move(
            "thr-narrow",
            narrow_vp,
            4.0,
            225.0,
            200.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert!(matches!(entered_narrow, ScrubMoveOutcome::Entered { .. }));
        let kept_left_edge = scrub.on_pointer_move(
            "thr-narrow",
            narrow_vp,
            4.0,
            80.0,
            300.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert!(!matches!(
            kept_left_edge,
            ScrubMoveOutcome::ExitedAndRestore(_)
        ));
        assert!(scrub.is_peeking());
        let exited_past_left = scrub.on_pointer_move(
            "thr-narrow",
            narrow_vp,
            4.0,
            79.0,
            300.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(exited_past_left, ScrubMoveOutcome::ExitedAndRestore(origin));
        assert!(!scrub.is_peeking());
    }

    #[test]
    fn wo178_click_lock_suppresses_entire_scrub_until_leave_and_reenter() {
        // Viewport x in [100, 1300] (width 1200 => right 200px forgiving zone is [1100, 1300]),
        // rail entry zone with inset 10 is [1252, 1300].
        let vp = ViewportRect {
            left: 100.0,
            top: 50.0,
            width: 1200.0,
            height: 600.0,
        };
        let rail_inset = 10.0;
        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
            make_anchor(7, "u-4", 4),
            make_anchor(9, "u-5", 5),
        ];
        let origin = sample_origin(false, 25, 12.0);
        let mut scrub = PromptScrubState::default();

        // 1. Enter scrub on anchor #0 and click to lock.
        let entered = scrub.on_pointer_move(
            "thr-178",
            vp,
            rail_inset,
            1275.0,
            90.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert_eq!(
            entered,
            ScrubMoveOutcome::Entered {
                target_index: 0,
                target_item_id: "u-1".into(),
                target_loaded: true,
            }
        );

        let locked = scrub.commit_lock().expect("click lock succeeds");
        assert_eq!(locked.item_id, "u-1");
        assert!(!scrub.is_peeking());
        assert!(scrub.suppressed_until_leave);
        assert!(scrub.bookmark_for_thread("thr-178").is_some());

        // 2. Sweep vertically across ALL 5 anchor bands inside the rail hot zone: never re-enters!
        for y in [95.0, 210.0, 340.0, 460.0, 590.0, 150.0] {
            let outcome = scrub.on_pointer_move(
                "thr-178",
                vp,
                rail_inset,
                1275.0,
                y,
                &anchors,
                |_| true,
                || unreachable!("must stay suppressed across all bands"),
            );
            assert_eq!(outcome, ScrubMoveOutcome::Noop);
            assert!(!scrub.is_peeking());
            assert!(scrub.suppressed_until_leave);
        }

        // 3. Drift left into the 200px forgiving zone (199px from right edge, outside rail) and
        //    slide back onto the rail WITHOUT leaving the 200px zone: MUST stay suppressed!
        assert!(scrub.should_skip_resting_pointer_move(vp, rail_inset, 1101.0, 320.0));
        assert!(scrub.suppressed_until_leave);
        let back_on_rail = scrub.on_pointer_move(
            "thr-178",
            vp,
            rail_inset,
            1275.0,
            460.0,
            &anchors,
            |_| true,
            || unreachable!("still suppressed before leaving 200px zone"),
        );
        assert_eq!(back_on_rail, ScrubMoveOutcome::Noop);
        assert!(!scrub.is_peeking());
        assert!(scrub.suppressed_until_leave);
        assert!(scrub.bookmark_for_thread("thr-178").is_some());

        // 4. Move left past 200px (201px from right edge -> x = 1099.0): clears suppression!
        let left_zone = scrub.on_pointer_move(
            "thr-178",
            vp,
            rail_inset,
            1099.0,
            460.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(left_zone, ScrubMoveOutcome::Noop);
        assert!(!scrub.suppressed_until_leave);

        // Moving inside 200px zone outside rail does not start scrub yet.
        let approach = scrub.on_pointer_move(
            "thr-178",
            vp,
            rail_inset,
            1180.0,
            460.0,
            &anchors,
            |_| true,
            || unreachable!(),
        );
        assert_eq!(approach, ScrubMoveOutcome::Noop);
        assert!(!scrub.is_peeking());

        // 5. Re-entering the right-edge rail hot zone opens a fresh Scrub-Peek session cleanly!
        let reopened = scrub.on_pointer_move(
            "thr-178",
            vp,
            rail_inset,
            1275.0,
            460.0,
            &anchors,
            |_| true,
            || sample_origin(false, 4, 0.0),
        );
        assert!(
            matches!(
                reopened,
                ScrubMoveOutcome::Entered {
                    target_index: 3,
                    ..
                }
            ),
            "expected fresh scrub on anchor #3 after leaving and re-entering, got {reopened:?}"
        );
        assert!(scrub.is_peeking());

        // 6. Leaving via top, bottom, right viewport boundary or on_viewport_leave also clears
        //    post-lock suppression so the next rail entry opens a fresh scrub.
        for (label, leave_pos) in [
            ("top", Some((1275.0, 49.0))),
            ("bottom", Some((1275.0, 651.0))),
            ("right", Some((1301.0, 300.0))),
            ("viewport_leave", None),
        ] {
            let _ = scrub.commit_lock().expect("lock before leave boundary test");
            assert!(scrub.suppressed_until_leave, "{label}: expected suppressed");
            if let Some((lx, ly)) = leave_pos {
                let _ = scrub.on_pointer_move(
                    "thr-178",
                    vp,
                    rail_inset,
                    lx,
                    ly,
                    &anchors,
                    |_| true,
                    || unreachable!(),
                );
            } else {
                let _ = scrub.on_viewport_leave();
            }
            assert!(
                !scrub.suppressed_until_leave,
                "{label}: leaving boundary must clear suppression"
            );
            let next_round = scrub.on_pointer_move(
                "thr-178",
                vp,
                rail_inset,
                1275.0,
                210.0,
                &anchors,
                |_| true,
                || origin.clone(),
            );
            assert!(
                matches!(next_round, ScrubMoveOutcome::Entered { .. }),
                "{label}: re-entering rail must open fresh scrub, got {next_round:?}"
            );
        }
    }

    #[test]
    fn wo178_catcher_and_forgiving_zone_share_200px_source_of_truth_with_zero_paint() {
        let src = include_str!("prompt_rail.rs").replace("\r\n", "\n");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src.as_str());

        assert!(
            !prod.contains("SCRUB_FORGIVING_WIDTH_RATIO"),
            "legacy 1/3 ratio constant must be removed"
        );
        assert!(prod.contains("pub const SCRUB_FORGIVING_WIDTH_PX: f32 = 200.0;"));

        let fn_start = prod
            .find("pub fn is_in_scrub_forgiving_zone")
            .expect("is_in_scrub_forgiving_zone exists");
        let fn_end = prod[fn_start..]
            .find("\n}\n")
            .map(|off| fn_start + off)
            .expect("is_in_scrub_forgiving_zone end");
        let fn_src = &prod[fn_start..fn_end];
        assert!(
            fn_src.contains("scrub_forgiving_zone_width("),
            "is_in_scrub_forgiving_zone must use shared scrub_forgiving_zone_width helper"
        );

        let catcher_block_start = prod
            .find("let forgiving_catcher =")
            .expect("forgiving_catcher block exists");
        let catcher_block_end = prod[catcher_block_start..]
            .find(".into_any_element()")
            .map(|off| catcher_block_start + off)
            .expect("forgiving_catcher end");
        let catcher_block_src = &prod[catcher_block_start..catcher_block_end];
        assert!(
            catcher_block_src.contains("scrub_forgiving_zone_width("),
            "forgiving_catcher must use shared scrub_forgiving_zone_width helper"
        );
        assert!(!catcher_block_src.contains(".bg("));
        assert!(!catcher_block_src.contains(".border_"));
        assert!(!catcher_block_src.contains(".shadow("));
        assert!(!catcher_block_src.contains(".cursor_"));
    }

    #[test]
    fn wo174_escape_cancels_scrub_and_restores_original_scroll_and_reset_cleans_all() {
        let vp = ViewportRect {
            left: 0.0,
            top: 0.0,
            width: 960.0,
            height: 600.0,
        };
        let anchors = vec![make_anchor(1, "u-1", 1), make_anchor(3, "u-2", 2)];
        let origin = sample_origin(false, 19, 64.0);
        let mut scrub = PromptScrubState::default();

        // Enter peek.
        let _ = scrub.on_pointer_move(
            "thr-esc",
            vp,
            10.0,
            940.0,
            80.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        assert!(scrub.is_peeking());

        // Esc immediately cancels and returns exact origin snapshot.
        let restored = scrub.cancel_escape().expect("Esc must restore origin");
        assert_eq!(restored, origin);
        assert!(!scrub.is_peeking());
        assert!(scrub.cancel_escape().is_none());

        // Re-enter, lock, then verify thread switch `reset()` wipes all state cleanly.
        let _ = scrub.on_pointer_move(
            "thr-esc",
            vp,
            10.0,
            940.0,
            80.0,
            &anchors,
            |_| true,
            || origin.clone(),
        );
        let _ = scrub.commit_lock().unwrap();
        assert!(scrub.bookmark_for_thread("thr-esc").is_some());
        assert!(scrub.reset());
        assert!(!scrub.is_peeking());
        assert!(scrub.bookmark_for_thread("thr-esc").is_none());
        assert!(!scrub.reset());
    }

    #[test]
    fn wo174_fallback_summaries_eliminate_empty_placeholder_for_image_annotation_skill_and_file() {
        // 1. Pure image message -> falls back to screenshot filename (never `（无文本提问）`).
        let pure_img = TranscriptItem::user_with_media(
            "u-img",
            "",
            "10:01",
            Vec::new(),
            Vec::new(),
            vec![sample_image(Some("cargo-build-e0502.png"), "img-1.png")],
        );
        // 2. Pure annotation message -> falls back to quote/note summary.
        let pure_ann = TranscriptItem::user_with_attachments(
            "u-ann",
            "",
            "10:02",
            Vec::new(),
            vec![DraftAnnotation::new(
                "ann-1",
                "a-1",
                0..12,
                "把 shell_tint 的不透明度从 0.45 降到 0.42",
                "这个改动在 Linux 上会不会透底？",
            )],
        );
        // 3. Pure quote-only annotation message -> falls back to quoted excerpt.
        let pure_quote = TranscriptItem::user_with_attachments(
            "u-quote",
            "",
            "10:03",
            Vec::new(),
            vec![DraftAnnotation::new(
                "ann-2",
                "a-2",
                0..10,
                "uniform_list 要求每行等高",
                "",
            )],
        );
        // 4. Pure Skill messages across Agy (`/grill-me`), Pi (`/skill:workorder`), Codex (`$systematic-debugging`).
        let pure_skill_agy = TranscriptItem::user("u-sk-agy", "/grill-me", "10:04");
        let pure_skill_pi = TranscriptItem::user("u-sk-pi", "/skill:workorder", "10:05");
        let pure_skill_codex = TranscriptItem::user("u-sk-codex", "$systematic-debugging", "10:06");
        // 5. Pure file attachment message (Windows absolute paths).
        let pure_files = TranscriptItem::user(
            "u-files",
            "C:\\repo\\transcript_virtual.rs\nC:\\repo\\scroll-anchor-trace.json",
            "10:07",
        );
        // 6. Pure thread reference message.
        let pure_ref = TranscriptItem::user_with_references(
            "u-ref",
            "",
            "10:08",
            vec![ThreadReference {
                uri: "p4d://local/threads/thr-99".into(),
                thread_id: "thr-99".into(),
                host_id: None,
                title: "WO-173 Skill 玉青胶囊".into(),
                harness: HarnessKind::Codex,
                pinned_item_seq: None,
            }],
        );
        // 7. Priority test: Skill beats annotation & image; annotation beats image; prose beats all.
        let skill_over_img = TranscriptItem::user_with_media(
            "u-prio-skill",
            "/skill:cocos-offline-prefab",
            "10:09",
            Vec::new(),
            Vec::new(),
            vec![sample_image(Some("panel.png"), "img-2.png")],
        );
        let ann_over_img = TranscriptItem::user_with_media(
            "u-prio-ann",
            "",
            "10:10",
            Vec::new(),
            vec![DraftAnnotation::new(
                "ann-3",
                "a-3",
                0..6,
                "侧栏选中态",
                "对比度不够",
            )],
            vec![sample_image(Some("light.png"), "img-3.png")],
        );
        let completely_empty = TranscriptItem::user("u-empty", "   \n  ", "10:11");

        let all_items = vec![
            (1, pure_img),
            (2, pure_ann),
            (3, pure_quote),
            (4, pure_skill_agy),
            (5, pure_skill_pi),
            (6, pure_skill_codex),
            (7, pure_files),
            (8, pure_ref),
            (9, skill_over_img),
            (10, ann_over_img),
            (11, completely_empty),
        ];

        let anchors = build_prompt_anchors_from_items(all_items.iter().map(|(s, it)| (*s, it)));
        assert_eq!(anchors.len(), all_items.len());

        for (anchor, (_, item)) in anchors.iter().zip(all_items.iter()) {
            assert!(
                !anchor.prompt_preview.trim().is_empty(),
                "anchor {} must not be empty",
                anchor.item_id
            );
            assert!(
                !anchor.prompt_preview.contains("无文本提问"),
                "anchor {} must never emit legacy placeholder: {}",
                anchor.item_id,
                anchor.prompt_preview
            );
            let resolved_loaded = resolve_prompt_anchor_summary(anchor, Some(item));
            let resolved_unloaded = resolve_prompt_anchor_summary(anchor, None);
            assert!(!resolved_loaded.contains("无文本提问"));
            assert!(!resolved_unloaded.contains("无文本提问"));
        }

        assert!(anchors[0].prompt_preview.contains("cargo-build-e0502.png"));
        assert!(anchors[1].prompt_preview.contains("shell_tint"));
        assert!(anchors[1].prompt_preview.contains("Linux"));
        assert!(anchors[2].prompt_preview.contains("uniform_list"));
        assert_eq!(anchors[3].prompt_preview, "/grill-me");
        assert_eq!(anchors[4].prompt_preview, "/workorder");
        assert_eq!(anchors[5].prompt_preview, "/systematic-debugging");
        assert!(anchors[6].prompt_preview.contains("transcript_virtual.rs"));
        assert!(anchors[6].prompt_preview.contains("scroll-anchor-trace.json"));
        assert!(anchors[7].prompt_preview.contains("WO-173 Skill 玉青胶囊"));
        assert_eq!(anchors[8].prompt_preview, "/cocos-offline-prefab");
        assert!(anchors[9].prompt_preview.contains("侧栏选中态"));
        assert_eq!(anchors[10].prompt_preview, "第 #11 轮提问");

        // Even if a legacy/stale unloaded anchor arrives with empty text or old placeholder,
        // `resolve_prompt_anchor_summary` sanitizes it cleanly.
        let legacy_placeholder = ThreadPromptAnchor {
            item_seq: 99,
            item_id: "u-stale".into(),
            turn_index: 7,
            prompt_preview: "（无文本提问）".into(),
            reply_preview: None,
            timestamp: "11:00".into(),
        };
        let sanitized = resolve_prompt_anchor_summary(&legacy_placeholder, None);
        assert_eq!(sanitized, "第 #7 轮提问");
        assert!(!sanitized.contains("无文本提问"));
    }

    #[test]
    fn wo174_same_height_alignment_clamps_smoothly_near_top_and_bottom() {
        let vh = 700.0;
        let item_h = 80.0;

        // Middle of viewport -> target bubble vertical center matches cursor height exactly.
        let mid_top = compute_same_height_target_top(350.0, item_h, vh);
        assert!((mid_top + item_h * 0.5 - 350.0).abs() < 1e-4);

        // Near top edge -> clamps cleanly below top status pill margin.
        let near_top = compute_same_height_target_top(10.0, item_h, vh);
        assert_eq!(near_top, SCRUB_TARGET_TOP_MARGIN);

        // Near bottom edge -> clamps cleanly above bottom margin.
        let near_bottom = compute_same_height_target_top(695.0, item_h, vh);
        assert_eq!(near_bottom, vh - item_h - SCRUB_TARGET_BOTTOM_MARGIN);

        // Oversized bubble taller than viewport -> pins cleanly at top margin.
        let tall = compute_same_height_target_top(400.0, 900.0, vh);
        assert_eq!(tall, SCRUB_TARGET_TOP_MARGIN);
    }

    #[test]
    fn wo174_target_turn_raw_range_isolates_only_target_turn() {
        let transcript = vec![
            TranscriptItem::user("u-1", "一问", "10:00"),
            TranscriptItem::assistant("a-1", "一答", "10:00", false),
            TranscriptItem::user("u-2", "二问", "10:01"),
            TranscriptItem::user("wake-2", "[workbench thread watch] done", "10:01"),
            TranscriptItem::assistant("a-2", "二答", "10:02", false),
            TranscriptItem::user("u-3", "三问", "10:03"),
        ];
        assert_eq!(resolve_scrub_target_turn_raw_range(&transcript, "u-1"), Some(0..2));
        // Watch wake notice inside turn 2 stays grouped in turn 2 rather than splitting it.
        assert_eq!(resolve_scrub_target_turn_raw_range(&transcript, "u-2"), Some(2..5));
        assert_eq!(resolve_scrub_target_turn_raw_range(&transcript, "u-3"), Some(5..6));
        assert_eq!(resolve_scrub_target_turn_raw_range(&transcript, "u-missing"), None);
    }

    #[test]
    fn wo174_prod_source_has_no_empty_placeholder_and_no_visible_corridor_markers() {
        let src = include_str!("prompt_rail.rs");
        let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
        let prod_code_only: String = prod
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        // Zero legacy placeholder text in rendering paths (only allowed in the defensive `!=` sanitizer check).
        let placeholder_occurrences = prod_code_only.matches("无文本提问").count();
        assert_eq!(
            placeholder_occurrences, 1,
            "production code may only reference the legacy placeholder inside the defensive sanitizer filter"
        );
        assert!(
            prod_code_only.contains("trimmed != \"（无文本提问）\""),
            "only defensive rejection of stale legacy placeholder is permitted"
        );
        // Forgiving click catcher must stay strictly transparent (no background/border/shadow/cursor).
        let catcher_start = prod
            .find("prompt-scrub-forgiving-catcher")
            .expect("forgiving catcher exists");
        let catcher_end = prod[catcher_start..]
            .find(".into_any_element()")
            .map(|off| catcher_start + off)
            .expect("catcher end");
        let catcher_src = &prod[catcher_start..catcher_end];
        assert!(!catcher_src.contains(".bg("));
        assert!(!catcher_src.contains(".border_"));
        assert!(!catcher_src.contains(".shadow("));
        assert!(!catcher_src.contains(".cursor_"));
    }

    #[test]
    fn wo060_right_edge_geometry_clears_resizer_and_scrollbar() {
        assert_eq!(rail_right(1600., 720.), RAIL_RIGHT_EDGE);
        assert_eq!(rail_right(1192., 960.), RAIL_RIGHT_EDGE);
        assert_eq!(rail_right(912., 720.), RAIL_RIGHT_EDGE);
        assert_eq!(rail_right(784., 720.), RAIL_RIGHT_MIN);
        assert_eq!(rail_right(1192., 1128.), RAIL_RIGHT_MIN);
        assert_eq!(rail_right(540., 720.), RAIL_RIGHT_MIN);

        for main_w in [784., 960., 1192., 1600.] {
            let max_content = main_w - 64.;
            let right_offset = rail_right(main_w, max_content);
            assert!(right_offset >= RAIL_RIGHT_MIN);
            assert!(right_offset <= RAIL_RIGHT_EDGE);
            assert!(right_offset + HIT <= (main_w - max_content) / 2. - 4.);
        }
    }

    #[test]
    fn wo060_compact_clustered_layout_centers_vertically_with_fixed_pitch() {
        let layout = compute_compact_rail_layout(10, 600.0, Some(4));
        assert_eq!(layout.visible_range, 0..10);
        assert!(!layout.has_more_above);
        assert!(!layout.has_more_below);
        assert_eq!(layout.slots[0].row_height, TICK_PITCH_DEFAULT);
        assert_eq!(layout.cluster_height, 10.0 * TICK_PITCH_DEFAULT);
        assert!((layout.cluster_top - (600.0 - 110.0) * 0.5).abs() < 1e-4);
        assert_eq!(layout.slots.len(), 10);
        assert!(
            layout
                .slots
                .windows(2)
                .all(|w| (w[1].center_y - w[0].center_y - TICK_PITCH_DEFAULT).abs() < 1e-4)
        );
        assert!(layout.slots.first().unwrap().row_top > 150.0);
        assert!(layout.slots.last().unwrap().row_top + TICK_PITCH_DEFAULT < 450.0);

        let single = compute_compact_rail_layout(1, 500.0, Some(0));
        assert_eq!(single.slots.len(), 1);
        assert!((single.slots[0].center_y - 250.0).abs() < 1e-4);
    }

    #[test]
    fn wo060_fisheye_wave_width_and_accent_curve_strictly_monotonic() {
        let rest_loaded = compute_wave_tick_metrics(2, None, PromptAnchorTickState::Loaded);
        let rest_active = compute_wave_tick_metrics(3, None, PromptAnchorTickState::Active);
        let rest_unloaded = compute_wave_tick_metrics(0, None, PromptAnchorTickState::Unloaded);
        assert_eq!(rest_loaded.width, TICK_WIDTH_REST);
        assert_eq!(rest_loaded.accent_mix, 0.0);
        assert_eq!(rest_active.width, TICK_WIDTH_ACTIVE_REST);
        assert_eq!(rest_active.accent_mix, 1.0);
        assert!(rest_unloaded.opacity < rest_loaded.opacity);

        let d0 = compute_wave_tick_metrics(5, Some(5), PromptAnchorTickState::Loaded);
        let d1_up = compute_wave_tick_metrics(4, Some(5), PromptAnchorTickState::Loaded);
        let d1_down = compute_wave_tick_metrics(6, Some(5), PromptAnchorTickState::Loaded);
        let d2_up = compute_wave_tick_metrics(3, Some(5), PromptAnchorTickState::Loaded);
        let d2_down = compute_wave_tick_metrics(7, Some(5), PromptAnchorTickState::Loaded);
        let d3 = compute_wave_tick_metrics(8, Some(5), PromptAnchorTickState::Loaded);

        assert_eq!(d1_up, d1_down);
        assert_eq!(d2_up, d2_down);
        assert!(d0.width >= 28.0 && d0.width <= 30.0);
        assert!(d1_up.width >= 20.0 && d1_up.width <= 22.0);
        assert!(d2_up.width >= 14.0 && d2_up.width <= 16.0);
        assert_eq!(d3.width, 10.0);
        assert!(d0.width > d1_up.width);
        assert!(d1_up.width > d2_up.width);
        assert!(d2_up.width > d3.width);
        assert!(d0.accent_mix > d1_up.accent_mix);
        assert!(d1_up.accent_mix > d2_up.accent_mix);
        assert!(d2_up.accent_mix > d3.accent_mix);
        assert_eq!(d3.accent_mix, 0.0);

        let far_active = compute_wave_tick_metrics(0, Some(5), PromptAnchorTickState::Active);
        assert_eq!(far_active.width, TICK_WIDTH_ACTIVE_REST);
        assert_eq!(far_active.accent_mix, 1.0);
    }

    #[test]
    fn wo060_overflow_window_slices_safely_for_large_anchor_counts_and_short_viewports() {
        let mid = compute_compact_rail_layout(100, 600.0, Some(50));
        assert_eq!(mid.visible_range.len(), MAX_VISIBLE_TICKS);
        assert!(mid.visible_range.contains(&50));
        assert!(mid.has_more_above);
        assert!(mid.has_more_below);
        assert!(mid.cluster_top >= 0.0);
        assert!(mid.cluster_top + mid.cluster_height <= 600.0 + 1e-4);

        let head = compute_compact_rail_layout(100, 600.0, Some(0));
        assert_eq!(head.visible_range, 0..MAX_VISIBLE_TICKS);
        assert!(!head.has_more_above);
        assert!(head.has_more_below);

        let tail = compute_compact_rail_layout(100, 600.0, Some(99));
        assert_eq!(tail.visible_range, (100 - MAX_VISIBLE_TICKS)..100);
        assert!(tail.has_more_above);
        assert!(!tail.has_more_below);

        let short = compute_compact_rail_layout(100, 180.0, Some(40));
        assert!(short.visible_range.len() < MAX_VISIBLE_TICKS);
        assert!(short.visible_range.contains(&40));
        assert!(short.cluster_top >= 0.0);
        assert!(short.cluster_top + short.cluster_height <= 180.0 + 1e-4);

        let tiny = compute_compact_rail_layout(10, 6.0, Some(3));
        assert_eq!(tiny.slots.len(), 1);
        assert!(tiny.cluster_top + tiny.cluster_height <= 6.0 + 1e-4);
        assert!(compute_compact_rail_layout(0, 500.0, None).slots.is_empty());
    }

    #[test]
    fn wo060_mix_hsla_interpolates_endpoints_and_preserves_target_alpha() {
        let gray = Hsla::from(rgb(0x808080));
        let brand = Hsla::from(rgb(0xf2bb7c));

        let c0 = Rgba::from(mix_hsla(gray, brand, 0.0, 0.48));
        let c55 = Rgba::from(mix_hsla(gray, brand, 0.55, 0.82));
        let c100 = Rgba::from(mix_hsla(gray, brand, 1.0, 0.98));

        assert!((c0.a - 0.48).abs() < 1e-4);
        assert!((c55.a - 0.82).abs() < 1e-4);
        assert!((c100.a - 0.98).abs() < 1e-4);
        assert!(c0.r < c55.r && c55.r < c100.r);
    }

    #[test]
    fn wo028_rail_visibility_and_loaded_boundary_detection() {
        assert!(!should_show_prompt_anchor_rail(0, 1440.0, 960.0));
        assert!(!should_show_prompt_anchor_rail(5, 780.0, 740.0));
        assert!(!should_show_prompt_anchor_rail(5, 1280.0, 420.0));
        assert!(should_show_prompt_anchor_rail(5, 1280.0, 540.0));
        assert!(should_show_prompt_anchor_rail(5, 1440.0, 960.0));

        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
            make_anchor(7, "u-4", 4),
        ];
        let thread = make_thread(
            vec![
                TranscriptItem::user("u-3", "第 3 轮提问", "10:02"),
                TranscriptItem::assistant("a-3", "第 3 轮回复", "10:02", false),
                TranscriptItem::user("u-4", "第 4 轮提问", "10:03"),
                TranscriptItem::assistant("a-4", "第 4 轮回复", "10:03", false),
            ],
            Some(5),
            true,
        );

        assert!(!is_prompt_anchor_loaded(&anchors[0], &thread));
        assert!(!is_prompt_anchor_loaded(&anchors[1], &thread));
        assert!(is_prompt_anchor_loaded(&anchors[2], &thread));
        assert!(is_prompt_anchor_loaded(&anchors[3], &thread));
        assert_eq!(first_loaded_anchor_index(&anchors, &thread), Some(2));

        let full_thread = make_thread(
            vec![
                TranscriptItem::user("u-1", "第 1 轮提问", "10:00"),
                TranscriptItem::user("u-2", "第 2 轮提问", "10:01"),
                TranscriptItem::user("u-3", "第 3 轮提问", "10:02"),
                TranscriptItem::user("u-4", "第 4 轮提问", "10:03"),
            ],
            Some(1),
            false,
        );
        assert_eq!(first_loaded_anchor_index(&anchors, &full_thread), None);
    }

    #[test]
    fn wo028_active_anchor_tracks_scroll_position_and_tail_state() {
        let anchors = vec![
            make_anchor(1, "u-1", 1),
            make_anchor(3, "u-2", 2),
            make_anchor(5, "u-3", 3),
            make_anchor(7, "u-4", 4),
        ];
        let transcript = vec![
            TranscriptItem::system_notice("sys-0", "已截断更早历史", "10:01"),
            TranscriptItem::user("u-3", "第 3 轮提问", "10:02"),
            TranscriptItem::assistant("a-3", "第 3 轮回复", "10:02", false),
            TranscriptItem::user("u-4", "第 4 轮提问", "10:03"),
            TranscriptItem::assistant("a-4", "第 4 轮回复", "10:03", false),
        ];

        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(1), true).as_deref(),
            Some("u-4")
        );
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(0), false).as_deref(),
            Some("u-3")
        );
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(2), false).as_deref(),
            Some("u-3")
        );
        assert_eq!(
            compute_active_prompt_anchor_id(&anchors, &transcript, Some(3), false).as_deref(),
            Some("u-4")
        );

        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[0], false, Some("u-4"), Some("u-1")),
            PromptAnchorTickState::LoadingTarget
        );
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[3], true, Some("u-4"), None),
            PromptAnchorTickState::Active
        );
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[2], true, Some("u-4"), None),
            PromptAnchorTickState::Loaded
        );
        assert_eq!(
            resolve_prompt_anchor_tick_state(&anchors[1], false, Some("u-4"), None),
            PromptAnchorTickState::Unloaded
        );
    }

    #[test]
    fn wo028_preview_card_top_clamps_within_viewport_bounds() {
        let vh = 560.0;
        let card_h = 184.0;
        let margin = PROMPT_RAIL_PREVIEW_MARGIN;

        assert_eq!(clamp_preview_card_top(20.0, card_h, vh, margin), margin);

        let max_top = vh - card_h - margin;
        assert_eq!(clamp_preview_card_top(540.0, card_h, vh, margin), max_top);

        assert_eq!(
            clamp_preview_card_top(280.0, card_h, vh, margin),
            280.0 - card_h * 0.5
        );

        assert_eq!(clamp_preview_card_top(60.0, card_h, 120.0, margin), margin);
    }
}
