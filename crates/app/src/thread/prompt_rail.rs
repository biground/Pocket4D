//! Right-edge minimalist virtualized "Session Prompt Collection" navigator (`WO-185`):
//! - Collapsed: flush right-edge slim handle (`22×74px`, left-only 8px radius, thin `<` chevron
//!   + quiet current turn number; hover widens gently to `24px` with warm amber glow, ~140ms open).
//! - Expanded: zero-dead-seam unified hover container covering all the way to `right: 0` (putting
//!   the 12px visual breathing margin inside right padding) + seamless invisible 12px bridge to the
//!   left free preview card + ~180ms leave hysteresis + pin lock + `Esc`/outside-click collapse.
//! - Body: ultra-clean single search+pin header + strictly virtualized `gpui::list` scrolling
//!   across 300–1000+ prompts (default anchored at bottom newest, zero manual pagination buttons,
//!   restrained `↓` scroll-to-bottom button only when away from newest).
//! - Free preview card on hover / `↑`/`↓` (never scrolls main transcript), click/`Enter` direct
//!   jump (with automatic unloaded-history hydration via `jump_to_prompt_anchor`).

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, Bounds, Context, Entity, Focusable as _, FontWeight, Hsla, Image,
    InteractiveElement, IntoElement, ListAlignment, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, ParentElement, Pixels, Rgba, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, WeakEntity, Window, canvas, div, img,
    list, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    DEFAULT_PROMPT_PREVIEW_MAX_CHARS, DraftAnnotation, FilePathAttachment, ImageAttachment,
    ThreadPromptAnchor, ThreadReference, ThreadSummary, TranscriptItem,
    split_trailing_file_paths, summarize_user_prompt_for_anchor,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::annotations::resolve_display_user_message_annotations;

const PROMPT_RAIL_MIN_VIEWPORT_WIDTH: f32 = 820.;
const PROMPT_RAIL_MIN_MAIN_WIDTH: f32 = 480.;
/// Legacy baseline lane width (DIP) used by `rail_right` & resizer clearance invariants (`WO-009`/`WO-060`).
const HIT: f32 = 24.;
/// Right-edge inset bounds (DIP) retained for `rail_right` resizer clearance invariants.
const RAIL_RIGHT_MIN: f32 = 4.;
const RAIL_RIGHT_EDGE: f32 = 10.;
#[cfg(test)]
const PROMPT_RAIL_PREVIEW_MARGIN: f32 = 12.;

/// Collapsed flush right-edge slim handle dimensions (`WO-185`).
pub const PROMPT_HANDLE_WIDTH: f32 = 22.0;
pub const PROMPT_HANDLE_HOVER_WIDTH: f32 = 24.0;
pub const PROMPT_HANDLE_HEIGHT: f32 = 74.0;
pub const PROMPT_HANDLE_RADIUS: f32 = 8.0;

/// Expanded virtualized prompt collection panel & preview card geometry (`WO-185`).
pub const PROMPT_DRAWER_WIDTH: f32 = 332.0;
pub const PROMPT_DRAWER_MIN_WIDTH: f32 = 240.0;
pub const PROMPT_DRAWER_RIGHT_INSET: f32 = 12.0;
pub const PROMPT_DRAWER_VERTICAL_INSET: f32 = 8.0;
pub const PROMPT_PREVIEW_WIDTH: f32 = 388.0;
pub const PROMPT_PREVIEW_MIN_WIDTH: f32 = 200.0;
pub const PROMPT_PREVIEW_GAP: f32 = 12.0;
pub const PROMPT_PREVIEW_MAX_HEIGHT: f32 = 440.0;
pub const PROMPT_PREVIEW_DEFAULT_HEIGHT: f32 = 220.0;

/// Hover open debounce (~140ms) and leave hysteresis (~180ms) (`WO-185`).
pub const PROMPT_NAV_HOVER_OPEN_DELAY_MS: u64 = 140;
pub const PROMPT_NAV_HOVER_CLOSE_DELAY_MS: u64 = 180;

/// Virtualized list row heights & overdraw (`WO-185`).
pub const PROMPT_NAV_ROW_HEIGHT_TEXT: f32 = 74.0;
pub const PROMPT_NAV_ROW_HEIGHT_MEDIA: f32 = 82.0;
pub const PROMPT_NAV_ROW_UNIFORM_HINT: f32 = 78.0;
pub const PROMPT_NAV_LIST_OVERDRAW_PX: f32 = 240.0;
/// Distance (DIP) from bottom newest prompt above which the minimal `↓` button appears (`WO-185`).
pub const PROMPT_NAV_SCROLL_BOTTOM_THRESHOLD_PX: f32 = 180.0;

/// Legacy constants retained strictly for `WO-060` unit tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const TICK_PITCH_DEFAULT: f32 = 11.;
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

/// Visual & behavioral state of one anchor (`WO-028`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub enum PromptAnchorTickState {
    LoadingTarget,
    Active,
    Loaded,
    Unloaded,
}

/// Primary attachment / modality category for one prompt turn (`WO-174` / `WO-185`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAnchorGlyphKind {
    Image,
    Annotation,
    File,
    Skill,
    Text,
}

/// Transcript viewport rectangle in window DIP coordinates (`WO-174` / `WO-185`).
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

/// Axis-aligned rectangle in window DIP coordinates with inclusive hit testing (`WO-185`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PromptNavRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl PromptNavRect {
    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        let left = f32::from(bounds.origin.x);
        let top = f32::from(bounds.origin.y);
        Self {
            left,
            top,
            right: left + f32::from(bounds.size.width),
            bottom: top + f32::from(bounds.size.height),
        }
    }

    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn is_valid(self) -> bool {
        self.left.is_finite()
            && self.top.is_finite()
            && self.right.is_finite()
            && self.bottom.is_finite()
            && self.right > self.left
            && self.bottom > self.top
    }

    /// Inclusive point-in-rect check so boundary pixels (such as `x == vp.right()`) never fall
    /// through into a dead seam.
    pub fn contains(self, x: f32, y: f32) -> bool {
        self.is_valid()
            && x.is_finite()
            && y.is_finite()
            && x >= self.left
            && x <= self.right
            && y >= self.top
            && y <= self.bottom
    }
}

/// Single-source-of-truth geometry shared by both pointer hit-testing and GPUI layout (`WO-185`).
///
/// Anti-jitter invariant:
/// - `drawer_hot_rect.right == vp.right()` (flush to `right: 0`, zero dead seam!).
/// - `drawer_hot_rect` strictly contains 100% of `handle_rect` & `handle_hover_rect`, so a
///   stationary mouse on the collapsed handle (including `x = right_edge`) remains inside the
///   expanded hot zone immediately after opening.
/// - When `preview_rect` is present, `bridge_rect` seamlessly fills the horizontal gap
///   `[preview_rect.right, drawer_hot_rect.left]` across the full drawer height so moving left
///   from any prompt row into the preview card (horizontally or diagonally) never leaves the zone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PromptNavigatorGeometry {
    pub handle_rect: PromptNavRect,
    pub handle_hover_rect: PromptNavRect,
    pub drawer_visual_rect: PromptNavRect,
    pub drawer_hot_rect: PromptNavRect,
    pub bridge_rect: Option<PromptNavRect>,
    pub preview_rect: Option<PromptNavRect>,
}

impl PromptNavigatorGeometry {
    /// Computes exact collapsed handle, expanded zero-dead-seam drawer hot zone, and optional
    /// left preview card + horizontal bridge geometry for `vp`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn compute(
        vp: ViewportRect,
        preview_anchor_vp_y_and_height: Option<(f32, f32)>,
        painted_preview_override: Option<PromptNavRect>,
    ) -> Option<Self> {
        Self::compute_with_top_clearance(
            vp,
            preview_anchor_vp_y_and_height,
            painted_preview_override,
            0.0,
        )
    }

    /// Variant of [`Self::compute`] that respects an upper clearance budget (DIP from `vp.top`,
    /// e.g. from the floating `Ctrl+F` find bar) when clamping `preview_rect` (`WO-184` × `WO-185`).
    pub fn compute_with_top_clearance(
        vp: ViewportRect,
        preview_anchor_vp_y_and_height: Option<(f32, f32)>,
        painted_preview_override: Option<PromptNavRect>,
        preview_top_clearance_px: f32,
    ) -> Option<Self> {
        if !vp.is_valid() {
            return None;
        }
        let vp_right = vp.right();
        let vp_bottom = vp.bottom();

        let handle_h = PROMPT_HANDLE_HEIGHT.min((vp.height - 2.0 * PROMPT_DRAWER_VERTICAL_INSET).max(24.0));
        let handle_top = vp.top + (vp.height - handle_h) * 0.5;
        let handle_rect = PromptNavRect {
            left: (vp_right - PROMPT_HANDLE_WIDTH).max(vp.left),
            top: handle_top,
            right: vp_right,
            bottom: handle_top + handle_h,
        };
        let handle_hover_rect = PromptNavRect {
            left: (vp_right - PROMPT_HANDLE_HOVER_WIDTH).max(vp.left),
            top: handle_top,
            right: vp_right,
            bottom: handle_top + handle_h,
        };

        let drawer_top = vp.top + PROMPT_DRAWER_VERTICAL_INSET;
        let drawer_bottom = (vp_bottom - PROMPT_DRAWER_VERTICAL_INSET).max(drawer_top + handle_h);
        let drawer_visual_right = (vp_right - PROMPT_DRAWER_RIGHT_INSET).max(vp.left);
        let max_drawer_w = (vp.width - PROMPT_DRAWER_RIGHT_INSET - 16.0).max(PROMPT_DRAWER_MIN_WIDTH);
        let drawer_w = PROMPT_DRAWER_WIDTH.min(max_drawer_w).min(vp.width);
        let drawer_visual_left = (drawer_visual_right - drawer_w).max(vp.left);

        let drawer_visual_rect = PromptNavRect {
            left: drawer_visual_left,
            top: drawer_top,
            right: drawer_visual_right,
            bottom: drawer_bottom,
        };
        // CRITICAL anti-jitter invariant: outer hover zone ALWAYS reaches flush `right: 0` (`vp_right`)
        // and spans vertically past `handle_rect`, so 100% of `handle_rect` is covered with ZERO seam.
        let drawer_hot_rect = PromptNavRect {
            left: drawer_visual_left.min(handle_hover_rect.left),
            top: drawer_top.min(handle_rect.top),
            right: vp_right,
            bottom: drawer_bottom.max(handle_rect.bottom),
        };

        let available_left = drawer_visual_left - vp.left - PROMPT_PREVIEW_GAP - 12.0;
        let (bridge_rect, preview_rect) = if let Some((anchor_vp_y, est_h)) =
            preview_anchor_vp_y_and_height
            && available_left >= PROMPT_PREVIEW_MIN_WIDTH
        {
            let preview_w = PROMPT_PREVIEW_WIDTH.min(available_left);
            let min_local_top = if preview_top_clearance_px.is_finite() {
                PROMPT_DRAWER_VERTICAL_INSET.max(preview_top_clearance_px)
            } else {
                PROMPT_DRAWER_VERTICAL_INSET
            };
            let max_avail_h = (vp.height - min_local_top - PROMPT_DRAWER_VERTICAL_INSET).max(120.0);
            let max_preview_h = PROMPT_PREVIEW_MAX_HEIGHT.min(max_avail_h);
            let preview_h = est_h.clamp(88.0, max_preview_h);
            let max_local_top =
                (vp.height - PROMPT_DRAWER_VERTICAL_INSET - preview_h).max(min_local_top);
            let clamped_local_top = (anchor_vp_y - preview_h * 0.5).clamp(min_local_top, max_local_top);
            let preview_right = drawer_visual_left - PROMPT_PREVIEW_GAP;
            let computed_preview = PromptNavRect {
                left: (preview_right - preview_w).max(vp.left + 8.0),
                top: vp.top + clamped_local_top,
                right: preview_right,
                bottom: vp.top + clamped_local_top + preview_h,
            };
            let effective_preview = painted_preview_override
                .filter(|r| r.is_valid())
                .unwrap_or(computed_preview);
            let bridge = PromptNavRect {
                left: effective_preview.right.min(preview_right),
                top: drawer_hot_rect.top.min(effective_preview.top),
                right: drawer_hot_rect.left,
                bottom: drawer_hot_rect.bottom.max(effective_preview.bottom),
            };
            (Some(bridge), Some(effective_preview))
        } else {
            (None, None)
        };

        Some(Self {
            handle_rect,
            handle_hover_rect,
            drawer_visual_rect,
            drawer_hot_rect,
            bridge_rect,
            preview_rect,
        })
    }

    /// Returns `true` if `(x, y)` hits the collapsed right-edge handle.
    pub fn contains_handle_point(&self, x: f32, y: f32, currently_hovered: bool) -> bool {
        if currently_hovered {
            self.handle_hover_rect.contains(x, y)
        } else {
            self.handle_rect.contains(x, y)
        }
    }

    /// Returns `true` if `(x, y)` lies anywhere inside the unified expanded hover zone:
    /// drawer + right-edge zero-seam margin + invisible left bridge + preview card.
    pub fn contains_expanded_point(&self, x: f32, y: f32) -> bool {
        self.drawer_hot_rect.contains(x, y)
            || self.bridge_rect.is_some_and(|r| r.contains(x, y))
            || self.preview_rect.is_some_and(|r| r.contains(x, y))
    }
}

/// Returns `true` when the Prompt Collection Navigator has at least one anchor and enough
/// horizontal space to dock cleanly without obscuring the reading column.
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

/// Computes the horizontal right-edge inset (DIP) reserved for the expanded prompt collection
/// drawer so the floating `Ctrl+F` find bar shifts left cleanly without overlap (`WO-184` × `WO-185`).
/// Returns `0.0` when collapsed or when the navigator is not shown.
pub fn prompt_nav_find_bar_reserved_right_px(
    is_open: bool,
    viewport_width: f32,
    main_width: f32,
    anchor_count: usize,
) -> f32 {
    if !is_open || !should_show_prompt_anchor_rail(anchor_count, viewport_width, main_width) {
        return 0.0;
    }
    let max_drawer_w =
        (main_width - PROMPT_DRAWER_RIGHT_INSET - 16.0).max(PROMPT_DRAWER_MIN_WIDTH);
    let drawer_w = PROMPT_DRAWER_WIDTH.min(max_drawer_w).min(main_width);
    let desired = PROMPT_DRAWER_RIGHT_INSET + drawer_w + PROMPT_PREVIEW_GAP;
    // Keep at least 280px + 16px margin for the find bar on very narrow panes.
    if main_width - desired >= 296.0 {
        desired
    } else {
        0.0
    }
}

/// Computes the legacy rail's right inset (DIP) retained for `WO-009` / `WO-060` / `WO-063`
/// reading-column resizer clearance invariants.
pub(crate) fn rail_right(main_width: f32, content_width: f32) -> f32 {
    let gutter = ((main_width - content_width) / 2.).max(32.);
    (gutter - (HIT + 4.)).clamp(RAIL_RIGHT_MIN, RAIL_RIGHT_EDGE)
}

/// Returns a guaranteed non-empty human-readable summary for `anchor` following the priority order
/// `正文 → Skill → 批注引文 → 截图/附件文件名 → 第 #N 轮提问` (`WO-174` / `WO-185`).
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

/// Classifies the primary modality glyph for one prompt turn with zero disk IO (`WO-174` / `WO-185`).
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

/// Returns `true` if `anchor` is currently loaded in `thread`'s resident transcript window.
#[cfg_attr(not(test), allow(dead_code))]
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
/// it (`idx > 0`).
#[cfg_attr(not(test), allow(dead_code))]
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

/// Resolves the single authoritative [`PromptAnchorTickState`] for one anchor (`WO-028`).
#[cfg_attr(not(test), allow(dead_code))]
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
#[cfg_attr(not(test), allow(dead_code))]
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

/// O(1) (at bottom) / O(log A) (scrolled) active prompt anchor index lookup backed by pre-indexed
/// `(raw_ix, anchor_ix)` positions built lazily when the prompt anchor cache rebuilds (`WO-183` / `WO-185`).
pub fn compute_active_prompt_anchor_index_indexed(
    anchors: &[ThreadPromptAnchor],
    loaded_positions: &[(usize, usize)],
    loaded_positions_monotonic: bool,
    top_transcript_index: Option<usize>,
    is_at_bottom: bool,
) -> Option<usize> {
    if anchors.is_empty() || loaded_positions.is_empty() {
        return None;
    }
    if is_at_bottom {
        let &(_, last_anchor_ix) = loaded_positions.last()?;
        return (last_anchor_ix < anchors.len()).then_some(last_anchor_ix);
    }
    let top_ix = top_transcript_index.unwrap_or(0);
    if loaded_positions_monotonic {
        let pos = loaded_positions.partition_point(|&(raw_ix, _)| raw_ix <= top_ix);
        let &(_, chosen_anchor_ix) = if pos > 0 {
            &loaded_positions[pos - 1]
        } else {
            &loaded_positions[0]
        };
        return (chosen_anchor_ix < anchors.len()).then_some(chosen_anchor_ix);
    }
    let mut latest: Option<usize> = None;
    for &(raw_ix, anchor_ix) in loaded_positions {
        if raw_ix <= top_ix {
            latest = Some(anchor_ix);
        }
    }
    let chosen = latest.unwrap_or(loaded_positions[0].1);
    (chosen < anchors.len()).then_some(chosen)
}

/// O(1) (at bottom) / O(log A) (scrolled) active prompt anchor ID lookup backed by pre-indexed
/// `(raw_ix, anchor_ix)` positions (`WO-183`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn compute_active_prompt_anchor_id_indexed(
    anchors: &[ThreadPromptAnchor],
    loaded_positions: &[(usize, usize)],
    loaded_positions_monotonic: bool,
    top_transcript_index: Option<usize>,
    is_at_bottom: bool,
) -> Option<String> {
    let chosen = compute_active_prompt_anchor_index_indexed(
        anchors,
        loaded_positions,
        loaded_positions_monotonic,
        top_transcript_index,
        is_at_bottom,
    )?;
    anchors.get(chosen).map(|a| a.item_id.clone())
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
#[cfg_attr(not(test), allow(dead_code))]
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

// ============================================================================
// WO-185: Cached Prompt Search Index & Filtered Pool (O(1) steady-state)
// ============================================================================

/// Pre-indexed metadata for one prompt anchor, built once per `anchors_revision` (`WO-185`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSearchEntry {
    pub anchor_index: usize,
    pub turn_index: usize,
    pub summary: String,
    pub searchable_lower: String,
    pub image_count: usize,
    pub file_count: usize,
    pub annotation_count: usize,
    pub has_media_row: bool,
    pub glyph_kind: PromptAnchorGlyphKind,
}

impl PromptSearchEntry {
    pub fn build(
        anchor_index: usize,
        anchor: &ThreadPromptAnchor,
        loaded_item: Option<&TranscriptItem>,
    ) -> Self {
        let summary = resolve_prompt_anchor_summary(anchor, loaded_item);
        let glyph_kind = classify_prompt_anchor_glyph(anchor, loaded_item);

        let mut searchable = String::with_capacity(summary.len() + 48);
        searchable.push('#');
        searchable.push_str(&anchor.turn_index.to_string());
        searchable.push('\n');
        searchable.push_str(&summary);

        let mut image_count = 0usize;
        let mut file_count = 0usize;
        let mut annotation_count = 0usize;

        if let Some(TranscriptItem::UserMessage {
            content,
            references,
            annotations,
            images,
            ..
        }) = loaded_item
        {
            let (display_content, effective_annotations) =
                resolve_display_user_message_annotations(content, annotations);
            let (body, trailing_files) = split_trailing_file_paths(&display_content);
            let body_trim = body.trim();
            if !body_trim.is_empty() {
                searchable.push('\n');
                searchable.push_str(body_trim);
            }
            for ann in &effective_annotations {
                if !ann.quote.trim().is_empty() {
                    searchable.push('\n');
                    searchable.push_str(ann.quote.trim());
                }
                if !ann.note.trim().is_empty() {
                    searchable.push('\n');
                    searchable.push_str(ann.note.trim());
                }
            }
            for img_att in images {
                searchable.push('\n');
                searchable.push_str(&img_att.display_name());
                if !img_att.rel_path.is_empty() {
                    searchable.push(' ');
                    searchable.push_str(&img_att.rel_path);
                }
            }
            for f in &trailing_files {
                searchable.push('\n');
                searchable.push_str(&f.display_name());
                searchable.push(' ');
                searchable.push_str(&f.path);
            }
            for r in references {
                if !r.title.trim().is_empty() {
                    searchable.push('\n');
                    searchable.push_str(r.title.trim());
                }
            }
            image_count = images.len();
            file_count = trailing_files.len();
            annotation_count = effective_annotations.len();
        }

        let has_media_row = image_count > 0
            || file_count > 0
            || annotation_count > 0
            || (loaded_item.is_none()
                && matches!(
                    glyph_kind,
                    PromptAnchorGlyphKind::Image
                        | PromptAnchorGlyphKind::File
                        | PromptAnchorGlyphKind::Annotation
                ));

        Self {
            anchor_index,
            turn_index: anchor.turn_index,
            summary,
            searchable_lower: searchable.to_lowercase(),
            image_count,
            file_count,
            annotation_count,
            has_media_row,
            glyph_kind,
        }
    }
}

/// Caches per-anchor search entries by `anchors_revision` and filtered indices by
/// `(anchors_revision, normalized_query)` so steady-state frames never scan 300+ prompts (`WO-185`).
#[derive(Debug, Default, Clone)]
pub struct PromptCollectionFilterCache {
    entries_revision: Option<u64>,
    entries: Vec<PromptSearchEntry>,
    filter_key: Option<(u64, String)>,
    unfiltered: bool,
    filtered_indices: Vec<usize>,
    entries_rebuild_count: u64,
    filter_rebuild_count: u64,
}

impl PromptCollectionFilterCache {
    pub fn clear(&mut self) {
        self.entries_revision = None;
        self.entries.clear();
        self.filter_key = None;
        self.unfiltered = true;
        self.filtered_indices.clear();
    }

    #[cfg(test)]
    pub fn entries_rebuild_count(&self) -> u64 {
        self.entries_rebuild_count
    }

    #[cfg(test)]
    pub fn filter_rebuild_count(&self) -> u64 {
        self.filter_rebuild_count
    }

    /// Synchronizes cached search entries and filtered indices for `(anchors_revision, query)`.
    /// Returns `true` iff the filtered pool was rebuilt (false on O(1) steady-state cache hit).
    pub fn sync(
        &mut self,
        anchors_revision: u64,
        anchors: &[ThreadPromptAnchor],
        anchor_raw_indices: &[Option<usize>],
        transcript: &[TranscriptItem],
        query: &str,
    ) -> bool {
        let normalized_query = query.trim().to_lowercase();
        let entries_hit = self.entries_revision == Some(anchors_revision)
            && self.entries.len() == anchors.len();
        if !entries_hit {
            self.entries.clear();
            self.entries.reserve(anchors.len());
            for (anchor_ix, anchor) in anchors.iter().enumerate() {
                let loaded_item = anchor_raw_indices
                    .get(anchor_ix)
                    .copied()
                    .flatten()
                    .and_then(|raw_ix| transcript.get(raw_ix))
                    .filter(|item| item.id() == anchor.item_id);
                self.entries
                    .push(PromptSearchEntry::build(anchor_ix, anchor, loaded_item));
            }
            self.entries_revision = Some(anchors_revision);
            self.entries_rebuild_count = self.entries_rebuild_count.saturating_add(1);
            self.filter_key = None;
        }

        if self
            .filter_key
            .as_ref()
            .is_some_and(|(rev, q)| *rev == anchors_revision && *q == normalized_query)
        {
            return false;
        }

        self.filtered_indices.clear();
        if normalized_query.is_empty() {
            self.unfiltered = true;
        } else {
            self.unfiltered = false;
            let tokens: Vec<&str> = normalized_query.split_whitespace().collect();
            for entry in &self.entries {
                if tokens
                    .iter()
                    .all(|tok| entry.searchable_lower.contains(tok))
                {
                    self.filtered_indices.push(entry.anchor_index);
                }
            }
        }
        self.filter_key = Some((anchors_revision, normalized_query));
        self.filter_rebuild_count = self.filter_rebuild_count.saturating_add(1);
        true
    }

    pub fn is_unfiltered(&self) -> bool {
        self.unfiltered
    }

    pub fn filtered_len(&self) -> usize {
        if self.unfiltered {
            self.entries.len()
        } else {
            self.filtered_indices.len()
        }
    }

    pub fn anchor_index_at(&self, pool_ix: usize) -> Option<usize> {
        if self.unfiltered {
            (pool_ix < self.entries.len()).then_some(pool_ix)
        } else {
            self.filtered_indices.get(pool_ix).copied()
        }
    }

    pub fn entry_at_anchor(&self, anchor_ix: usize) -> Option<&PromptSearchEntry> {
        self.entries.get(anchor_ix)
    }

    #[cfg(test)]
    pub fn entry_at_pool(&self, pool_ix: usize) -> Option<&PromptSearchEntry> {
        let anchor_ix = self.anchor_index_at(pool_ix)?;
        self.entry_at_anchor(anchor_ix)
    }
}

// ============================================================================
// WO-185: Prompt Navigator State Machine (Anti-Jitter, Pin, Virtual List)
// ============================================================================

/// Side effect requested by [`PromptNavigatorState::on_pointer_move`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptNavPointerAction {
    Noop,
    Redraw,
    ArmHoverOpen { token: u64 },
    CancelHoverOpen,
    ArmHoverClose { token: u64 },
    CancelHoverClose,
}

/// Outcome of handling `Escape` inside [`PromptNavigatorState::on_escape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptNavEscapeOutcome {
    Unhandled,
    ClearSearch,
    Collapsed,
    ClearedPreview,
}

/// Authoritative state machine and virtualized list controller for the right-edge Session Prompt
/// Collection Navigator (`WO-185`).
pub struct PromptNavigatorState {
    pub thread_id: Option<String>,
    pub open: bool,
    pub pinned: bool,
    pub handle_hovered: bool,
    pub pointer_in_expanded_zone: bool,
    pub last_pointer_pos: Option<(f32, f32)>,
    pub hover_open_gen: u64,
    pub hover_close_gen: u64,
    pub hover_open_pending: bool,
    pub hover_close_pending: bool,
    pub query: String,
    pub filter_cache: PromptCollectionFilterCache,
    pub focused_pool_idx: Option<usize>,
    pub preview_anchor_idx: Option<usize>,
    pub preview_anchor_vp_y: Option<f32>,
    pub preview_estimated_height: f32,
    pub preview_top_clearance_px: f32,
    pub show_scroll_to_bottom: bool,
    pub list_state: ListState,
    painted_preview_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    last_synced_list_sig: Option<(String, u64, String)>,
    initialized_bottom_for_thread: Option<String>,
}

impl Default for PromptNavigatorState {
    fn default() -> Self {
        let list_state = ListState::new(0, ListAlignment::Top, px(PROMPT_NAV_LIST_OVERDRAW_PX))
            .with_uniform_item_height(px(PROMPT_NAV_ROW_UNIFORM_HINT));
        Self {
            thread_id: None,
            open: false,
            pinned: false,
            handle_hovered: false,
            pointer_in_expanded_zone: false,
            last_pointer_pos: None,
            hover_open_gen: 0,
            hover_close_gen: 0,
            hover_open_pending: false,
            hover_close_pending: false,
            query: String::new(),
            filter_cache: PromptCollectionFilterCache::default(),
            focused_pool_idx: None,
            preview_anchor_idx: None,
            preview_anchor_vp_y: None,
            preview_estimated_height: PROMPT_PREVIEW_DEFAULT_HEIGHT,
            preview_top_clearance_px: 0.0,
            show_scroll_to_bottom: false,
            list_state,
            painted_preview_bounds: Rc::new(Cell::new(None)),
            last_synced_list_sig: None,
            initialized_bottom_for_thread: None,
        }
    }
}

impl PromptNavigatorState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn clear_painted_preview_bounds(&self) {
        self.painted_preview_bounds.set(None);
    }

    pub fn painted_preview_rect(&self) -> Option<PromptNavRect> {
        self.painted_preview_bounds
            .get()
            .map(PromptNavRect::from_bounds)
            .filter(|r| r.is_valid())
    }

    pub fn geometry_for_viewport(&self, vp: ViewportRect) -> Option<PromptNavigatorGeometry> {
        let preview_hint = self.preview_anchor_idx.map(|_| {
            let anchor_y = self.preview_anchor_vp_y.unwrap_or(vp.height * 0.5);
            (anchor_y, self.preview_estimated_height)
        });
        let painted = self
            .preview_anchor_idx
            .and_then(|_| self.painted_preview_rect());
        PromptNavigatorGeometry::compute_with_top_clearance(
            vp,
            preview_hint,
            painted,
            self.preview_top_clearance_px,
        )
    }

    /// Resets transient open/hover/search/preview state on thread switch (preserving nothing stale).
    pub fn reset_for_thread_switch(&mut self) {
        self.thread_id = None;
        self.open = false;
        self.pinned = false;
        self.handle_hovered = false;
        self.pointer_in_expanded_zone = false;
        self.last_pointer_pos = None;
        self.hover_open_pending = false;
        self.hover_close_pending = false;
        self.hover_open_gen = self.hover_open_gen.wrapping_add(1);
        self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
        self.query.clear();
        self.filter_cache.clear();
        self.focused_pool_idx = None;
        self.preview_anchor_idx = None;
        self.preview_anchor_vp_y = None;
        self.preview_estimated_height = PROMPT_PREVIEW_DEFAULT_HEIGHT;
        self.show_scroll_to_bottom = false;
        self.last_synced_list_sig = None;
        self.initialized_bottom_for_thread = None;
        self.painted_preview_bounds.set(None);
        self.list_state
            .reset_with_uniform_height(0, px(PROMPT_NAV_ROW_UNIFORM_HINT));
    }

    /// Opens the prompt collection panel immediately, canceling pending hover timers.
    pub fn open_panel(&mut self) -> bool {
        self.hover_open_pending = false;
        self.hover_close_pending = false;
        self.hover_open_gen = self.hover_open_gen.wrapping_add(1);
        self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
        let changed = !self.open;
        self.open = true;
        self.handle_hovered = false;
        self.pointer_in_expanded_zone = true;
        changed
    }

    /// Collapses the panel unless pinned (or forced via `force_unpin`, e.g. `Alt+P`).
    pub fn collapse_panel(&mut self, force_unpin: bool) -> bool {
        self.hover_open_pending = false;
        self.hover_close_pending = false;
        self.hover_open_gen = self.hover_open_gen.wrapping_add(1);
        self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
        if self.pinned && !force_unpin {
            return false;
        }
        if force_unpin {
            self.pinned = false;
        }
        let changed = self.open || self.preview_anchor_idx.is_some();
        self.open = false;
        self.pointer_in_expanded_zone = false;
        self.focused_pool_idx = None;
        self.preview_anchor_idx = None;
        self.preview_anchor_vp_y = None;
        self.painted_preview_bounds.set(None);
        changed
    }

    /// Cancels any pending hover-close timer and advances `hover_close_gen` so stale tasks
    /// cannot fire and future pointer exits cleanly re-arm (`WO-185` R-1 P2-1).
    pub fn cancel_pending_hover_close(&mut self) -> bool {
        let had = self.hover_close_pending;
        self.hover_close_pending = false;
        self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
        had
    }

    /// Toggles pin lock. Always clears any pending hover-close flag and opens when pinning.
    pub fn toggle_pinned(&mut self) -> bool {
        self.pinned = !self.pinned;
        let _ = self.cancel_pending_hover_close();
        if self.pinned && !self.open {
            self.open = true;
        }
        self.pinned
    }

    pub fn set_query(&mut self, next_query: String) -> bool {
        if self.query == next_query {
            return false;
        }
        self.query = next_query;
        self.focused_pool_idx = None;
        self.preview_anchor_idx = None;
        self.preview_anchor_vp_y = None;
        self.painted_preview_bounds.set(None);
        true
    }

    pub fn clear_preview(&mut self) -> bool {
        let had = self.preview_anchor_idx.is_some() || self.focused_pool_idx.is_some();
        self.preview_anchor_idx = None;
        self.preview_anchor_vp_y = None;
        self.focused_pool_idx = None;
        self.painted_preview_bounds.set(None);
        had
    }

    /// Sets the active hovered/focused preview row without touching main transcript scroll.
    pub fn set_preview(
        &mut self,
        pool_ix: usize,
        anchor_ix: usize,
        row_center_vp_y: Option<f32>,
        estimated_height: f32,
    ) -> bool {
        let same_target =
            self.focused_pool_idx == Some(pool_ix) && self.preview_anchor_idx == Some(anchor_ix);
        let y_changed = match (self.preview_anchor_vp_y, row_center_vp_y) {
            (Some(old), Some(new)) => (old - new).abs() >= 4.0,
            (None, Some(_)) => true,
            _ => false,
        };
        if same_target && !y_changed {
            return false;
        }
        self.focused_pool_idx = Some(pool_ix);
        self.preview_anchor_idx = Some(anchor_ix);
        if let Some(y) = row_center_vp_y {
            self.preview_anchor_vp_y = Some(y);
        }
        self.preview_estimated_height = estimated_height.clamp(88.0, PROMPT_PREVIEW_MAX_HEIGHT);
        if !same_target {
            self.painted_preview_bounds.set(None);
        }
        true
    }

    /// Processes one window-coordinate pointer move against the zero-dead-seam geometry (`WO-185`).
    ///
    /// `hold_open`: true when the panel should not auto-collapse on pointer exit (e.g. search
    /// input focused or image lightbox open).
    pub fn on_pointer_move(
        &mut self,
        vp: ViewportRect,
        pointer_x: f32,
        pointer_y: f32,
        hold_open: bool,
    ) -> PromptNavPointerAction {
        if pointer_x.is_finite() && pointer_y.is_finite() {
            self.last_pointer_pos = Some((pointer_x, pointer_y));
        }
        let Some(geom) = self.geometry_for_viewport(vp) else {
            return PromptNavPointerAction::Noop;
        };

        if !self.open {
            let over_handle = geom.contains_handle_point(pointer_x, pointer_y, self.handle_hovered);
            if over_handle {
                let became_hovered = !self.handle_hovered;
                self.handle_hovered = true;
                if !self.hover_open_pending {
                    self.hover_open_pending = true;
                    self.hover_open_gen = self.hover_open_gen.wrapping_add(1);
                    return PromptNavPointerAction::ArmHoverOpen {
                        token: self.hover_open_gen,
                    };
                }
                return if became_hovered {
                    PromptNavPointerAction::Redraw
                } else {
                    PromptNavPointerAction::Noop
                };
            }
            let was_hovered = self.handle_hovered;
            self.handle_hovered = false;
            if self.hover_open_pending {
                self.hover_open_pending = false;
                self.hover_open_gen = self.hover_open_gen.wrapping_add(1);
                return PromptNavPointerAction::CancelHoverOpen;
            }
            return if was_hovered {
                PromptNavPointerAction::Redraw
            } else {
                PromptNavPointerAction::Noop
            };
        }

        // Expanded state: unified hot zone covers flush `right: 0` + drawer + bridge + preview card.
        let in_hot_zone = geom.contains_expanded_point(pointer_x, pointer_y);
        self.pointer_in_expanded_zone = in_hot_zone;

        if in_hot_zone {
            if self.hover_close_pending {
                self.hover_close_pending = false;
                self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
                return PromptNavPointerAction::CancelHoverClose;
            }
            return PromptNavPointerAction::Noop;
        }

        if self.pinned || hold_open {
            if self.hover_close_pending {
                self.hover_close_pending = false;
                self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
                return PromptNavPointerAction::CancelHoverClose;
            }
            return PromptNavPointerAction::Noop;
        }

        if !self.hover_close_pending {
            self.hover_close_pending = true;
            self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
            return PromptNavPointerAction::ArmHoverClose {
                token: self.hover_close_gen,
            };
        }
        PromptNavPointerAction::Noop
    }

    /// Called when the pointer leaves the transcript viewport.
    ///
    /// Guards against false hover-leave signals (`WO-185` R-1 P1-1): if the current (or most
    /// recently recorded) pointer coordinate still lies inside `geometry.contains_expanded_point`,
    /// never arms `ArmHoverClose`.
    pub fn on_viewport_leave(
        &mut self,
        vp: ViewportRect,
        current_pointer: Option<(f32, f32)>,
        hold_open: bool,
    ) -> PromptNavPointerAction {
        if !self.open {
            let had_hover = self.handle_hovered || self.hover_open_pending;
            self.handle_hovered = false;
            self.hover_open_pending = false;
            self.hover_open_gen = self.hover_open_gen.wrapping_add(1);
            return if had_hover {
                PromptNavPointerAction::CancelHoverOpen
            } else {
                PromptNavPointerAction::Noop
            };
        }
        let probe = current_pointer
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .or(self.last_pointer_pos);
        if let Some((px_x, px_y)) = probe
            && let Some(geom) = self.geometry_for_viewport(vp)
            && geom.contains_expanded_point(px_x, px_y)
        {
            self.pointer_in_expanded_zone = true;
            return if self.cancel_pending_hover_close() {
                PromptNavPointerAction::CancelHoverClose
            } else {
                PromptNavPointerAction::Noop
            };
        }
        self.pointer_in_expanded_zone = false;
        if self.pinned || hold_open {
            return if self.cancel_pending_hover_close() {
                PromptNavPointerAction::CancelHoverClose
            } else {
                PromptNavPointerAction::Noop
            };
        }
        if !self.hover_close_pending {
            self.hover_close_pending = true;
            self.hover_close_gen = self.hover_close_gen.wrapping_add(1);
            return PromptNavPointerAction::ArmHoverClose {
                token: self.hover_close_gen,
            };
        }
        PromptNavPointerAction::Noop
    }

    /// Fires after [`PROMPT_NAV_HOVER_OPEN_DELAY_MS`]; opens only if generation & hover still match.
    pub fn on_hover_open_timer_fired(&mut self, token: u64) -> bool {
        if self.open || !self.hover_open_pending || self.hover_open_gen != token || !self.handle_hovered
        {
            return false;
        }
        self.open_panel()
    }

    /// Fires after [`PROMPT_NAV_HOVER_CLOSE_DELAY_MS`]; collapses only if still outside & unpinned.
    pub fn on_hover_close_timer_fired(&mut self, token: u64, hold_open: bool) -> bool {
        if !self.open
            || self.pinned
            || hold_open
            || !self.hover_close_pending
            || self.hover_close_gen != token
            || self.pointer_in_expanded_zone
        {
            return false;
        }
        self.collapse_panel(false)
    }

    /// Handles `Escape` with priority: clear focused non-empty search → collapse unpinned panel →
    /// dismiss preview card while pinned.
    pub fn on_escape(
        &mut self,
        search_has_text: bool,
        search_focused: bool,
    ) -> PromptNavEscapeOutcome {
        if !self.open {
            return PromptNavEscapeOutcome::Unhandled;
        }
        if search_focused && search_has_text {
            self.set_query(String::new());
            return PromptNavEscapeOutcome::ClearSearch;
        }
        if !self.pinned {
            self.collapse_panel(false);
            return PromptNavEscapeOutcome::Collapsed;
        }
        if self.clear_preview() {
            return PromptNavEscapeOutcome::ClearedPreview;
        }
        PromptNavEscapeOutcome::Unhandled
    }

    /// Handles click outside the expanded unified hot zone.
    pub fn on_outside_click(&mut self, hold_open: bool) -> bool {
        if !self.open || self.pinned || hold_open {
            return false;
        }
        self.collapse_panel(false)
    }

    /// Called right after clicking/pressing `Enter` to jump to a prompt: auto-collapses when
    /// unpinned and stays open when pinned.
    pub fn on_item_jumped(&mut self) -> bool {
        if self.pinned {
            return false;
        }
        self.collapse_panel(false)
    }

    /// Steps keyboard focus (`↑`/`↓`) across the virtualized filtered pool, scrolling the list to
    /// reveal the selected row and updating the left free preview target.
    pub fn step_focus(&mut self, delta: isize, vp_top: Option<f32>) -> Option<(usize, usize)> {
        let len = self.filter_cache.filtered_len();
        if len == 0 || delta == 0 {
            return None;
        }
        let next_pool_ix = match self.focused_pool_idx {
            Some(cur) if cur < len => {
                (cur as isize + delta).clamp(0, (len - 1) as isize) as usize
            }
            _ => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };
        let anchor_ix = self.filter_cache.anchor_index_at(next_pool_ix)?;
        self.list_state.scroll_to_reveal_item(next_pool_ix);
        self.update_scroll_to_bottom_flag();
        let row_center_vp_y = vp_top.and_then(|top| {
            self.list_state.bounds_for_item(next_pool_ix).map(|b| {
                f32::from(b.top()) - top + f32::from(b.size.height) * 0.5
            })
        });
        self.focused_pool_idx = Some(next_pool_ix);
        self.preview_anchor_idx = Some(anchor_ix);
        if let Some(y) = row_center_vp_y {
            self.preview_anchor_vp_y = Some(y);
        }
        self.painted_preview_bounds.set(None);
        Some((next_pool_ix, anchor_ix))
    }

    /// Scrolls the virtualized prompt list immediately to the bottom newest prompt.
    pub fn scroll_to_bottom(&mut self) {
        if self.list_state.item_count() > 0 {
            self.list_state.scroll_to_end();
        }
        self.show_scroll_to_bottom = false;
    }

    /// Recomputes whether the minimal `↓` scroll-to-bottom button should be shown (strictly ONLY
    /// when scrolled meaningfully away from the bottom newest prompt).
    pub fn update_scroll_to_bottom_flag(&mut self) -> bool {
        let count = self.list_state.item_count();
        let next = if count <= 1 {
            false
        } else {
            let max_y = f32::from(self.list_state.max_offset_for_scrollbar().y);
            let cur_y = -f32::from(self.list_state.scroll_px_offset_for_scrollbar().y);
            if max_y.is_finite() && cur_y.is_finite() && max_y > 1.0 {
                (max_y - cur_y) > PROMPT_NAV_SCROLL_BOTTOM_THRESHOLD_PX
            } else {
                // Before first layout paint, infer from logical scroll top vs end anchor.
                let top = self.list_state.logical_scroll_top();
                top.item_ix < count.saturating_sub(8)
            }
        };
        let changed = self.show_scroll_to_bottom != next;
        self.show_scroll_to_bottom = next;
        changed
    }

    /// Synchronizes cached search index, filtered results, and GPUI `ListState` for the active
    /// thread using `(anchors_revision, query)` O(1) cache hits (`WO-185`).
    pub fn sync_with_anchors(
        &mut self,
        thread_id: &str,
        anchors_revision: u64,
        anchors: &[ThreadPromptAnchor],
        anchor_raw_indices: &[Option<usize>],
        transcript: &[TranscriptItem],
    ) {
        let thread_changed = self.thread_id.as_deref() != Some(thread_id);
        if thread_changed {
            self.thread_id = Some(thread_id.to_string());
            self.focused_pool_idx = None;
            self.preview_anchor_idx = None;
            self.preview_anchor_vp_y = None;
            self.painted_preview_bounds.set(None);
            self.initialized_bottom_for_thread = None;
        }

        let normalized_query = self.query.trim().to_lowercase();
        let filter_changed = self.filter_cache.sync(
            anchors_revision,
            anchors,
            anchor_raw_indices,
            transcript,
            &self.query,
        );

        let sig_matches = !thread_changed
            && !filter_changed
            && self
                .last_synced_list_sig
                .as_ref()
                .is_some_and(|(tid, rev, q)| {
                    tid == thread_id && *rev == anchors_revision && *q == normalized_query
                });
        if sig_matches && self.list_state.item_count() == self.filter_cache.filtered_len() {
            return;
        }

        let query_changed = self
            .last_synced_list_sig
            .as_ref()
            .is_some_and(|(_, _, prev_q)| *prev_q != normalized_query);
        let needs_initial_bottom =
            self.initialized_bottom_for_thread.as_deref() != Some(thread_id);
        let prev_count = self.list_state.item_count();
        let prev_scroll_top = self.list_state.logical_scroll_top();
        let was_near_bottom = !self.show_scroll_to_bottom
            || prev_scroll_top.item_ix >= prev_count;

        let next_count = self.filter_cache.filtered_len();
        let can_tail_splice = !thread_changed
            && !query_changed
            && !needs_initial_bottom
            && self.filter_cache.is_unfiltered()
            && prev_count > 0
            && next_count > prev_count;

        if can_tail_splice {
            // Preserve measured rows and non-bottom scroll anchor cleanly on live turn append (`WO-185` R-1 P2-2).
            self.list_state
                .splice(prev_count..prev_count, next_count - prev_count);
            if was_near_bottom {
                self.list_state.scroll_to_end();
                self.show_scroll_to_bottom = false;
            } else {
                self.update_scroll_to_bottom_flag();
            }
        } else {
            self.list_state
                .reset_with_uniform_height(next_count, px(PROMPT_NAV_ROW_UNIFORM_HINT));
            if next_count > 0 && (needs_initial_bottom || query_changed || was_near_bottom) {
                self.list_state.scroll_to_end();
                self.show_scroll_to_bottom = false;
            } else if next_count > 0 && !thread_changed && !query_changed {
                let restored_ix = prev_scroll_top.item_ix.min(next_count - 1);
                self.list_state.scroll_to(gpui::ListOffset {
                    item_ix: restored_ix,
                    offset_in_item: prev_scroll_top.offset_in_item,
                });
                self.update_scroll_to_bottom_flag();
            } else {
                self.update_scroll_to_bottom_flag();
            }
        }

        self.initialized_bottom_for_thread = Some(thread_id.to_string());
        self.last_synced_list_sig = Some((
            thread_id.to_string(),
            anchors_revision,
            normalized_query,
        ));

        if let Some(pool_ix) = self.focused_pool_idx {
            if let Some(anchor_ix) = self.filter_cache.anchor_index_at(pool_ix) {
                self.preview_anchor_idx = Some(anchor_ix);
            } else {
                self.focused_pool_idx = None;
                self.preview_anchor_idx = None;
                self.painted_preview_bounds.set(None);
            }
        }
    }
}

// ============================================================================
// WO-185: GPUI Overlays Rendering (Collapsed Handle + Expanded Virtual Drawer + Free Preview)
// ============================================================================

pub struct PromptNavigatorProps<'a> {
    pub thread: &'a ThreadSummary,
    pub anchors: &'a [ThreadPromptAnchor],
    pub anchor_raw_indices: Option<&'a [Option<usize>]>,
    /// Pre-computed O(1)/O(log A) active anchor index into `anchors` (`WO-185` R-1 P2-3).
    pub active_anchor_index: Option<usize>,
    pub nav_state: &'a PromptNavigatorState,
    pub search_input: &'a Entity<InputState>,
    pub transcript_vp: ViewportRect,
    /// Upper vertical clearance (DIP from top of transcript viewport, e.g. from open `Ctrl+F`
    /// find bar) so `prompt-nav-preview-card` clamps cleanly below it (`WO-184` × `WO-185`).
    pub preview_top_clearance_px: f32,
    pub viewport_width: f32,
    pub main_width: f32,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Overlay bundle mounted inside `workbench-thread-transcript-viewport` (`WO-185` R-1 P1-2).
pub struct PromptNavigatorOverlays {
    pub preview_card: Option<AnyElement>,
    pub main_element: AnyElement,
}

fn estimate_preview_card_height(
    anchor: &ThreadPromptAnchor,
    loaded_item: Option<&TranscriptItem>,
    max_h: f32,
) -> f32 {
    let mut est = 64.0_f32;
    if let Some(TranscriptItem::UserMessage {
        content,
        references,
        annotations,
        images,
        ..
    }) = loaded_item
    {
        let (display_content, effective_anns) =
            resolve_display_user_message_annotations(content, annotations);
        let (body, trailing_files) = split_trailing_file_paths(&display_content);
        if !effective_anns.is_empty() {
            est += effective_anns.len() as f32 * 64.0;
        }
        if images.len() == 1 {
            est += 188.0;
        } else if !images.is_empty() {
            let rows = images.len().div_ceil(2).min(2);
            est += rows as f32 * 108.0;
        }
        if !body.trim().is_empty() {
            let chars = body.trim().chars().count();
            let lines = (chars / 28).max(1).min(12);
            est += lines as f32 * 22.0 + 18.0;
        }
        if !trailing_files.is_empty() || !references.is_empty() {
            est += 42.0;
        }
    } else {
        let chars = anchor.prompt_preview.chars().count();
        let lines = (chars / 28).max(1).min(6);
        est += lines as f32 * 22.0 + 24.0;
    }
    est.clamp(108.0, max_h.max(108.0))
}

/// Renders either:
/// - Collapsed: slim flush right-edge handle (`22×74px`, `right: 0`, `<` + quiet turn number), OR
/// - Expanded: zero-dead-seam unified right-edge drawer (`gpui::list` virtualized) + optional left
///   zero-noise free preview card with full prompt text, annotations, clickable image thumbnails
///   (opening the existing Lightbox), and file capsules.
pub fn render_prompt_navigator_overlays(
    props: PromptNavigatorProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> Option<PromptNavigatorOverlays> {
    if !should_show_prompt_anchor_rail(props.anchors.len(), props.viewport_width, props.main_width)
    {
        return None;
    }

    let theme = cx.global::<GpuiTheme>().clone();
    let total_turns = props.anchors.len();
    let vp = if props.transcript_vp.is_valid() {
        props.transcript_vp
    } else {
        ViewportRect {
            left: 0.0,
            top: 0.0,
            width: props.main_width.max(480.0),
            height: 600.0,
        }
    };

    // Strictly O(1) active turn resolution directly from pre-indexed anchor position (`WO-185` R-1 P2-3).
    let active_anchor_index = props.active_anchor_index;
    let active_turn_num = active_anchor_index
        .and_then(|ix| props.anchors.get(ix))
        .map(|a| a.turn_index)
        .unwrap_or_else(|| props.anchors.last().map_or(total_turns, |a| a.turn_index));

    // O(1) pending-attention gate honoring both `has_pending_interactions()` and
    // `ThreadRunState::NeedsAttention` with zero full-transcript scan when idle (`WO-183` P2-3).
    let has_pending_attention = props.thread.has_pending_interactions()
        || props.thread.state == workbench_core::model::ThreadRunState::NeedsAttention;

    // ========================================================================
    // 1. Collapsed State: Slim Flush Right-Edge Handle (`22×74px`, `right: 0`)
    // ========================================================================
    if !props.nav_state.open {
        let hovered = props.nav_state.handle_hovered;
        let handle_h = PROMPT_HANDLE_HEIGHT.min((vp.height - 2.0 * PROMPT_DRAWER_VERTICAL_INSET).max(24.0));
        let handle_top = ((vp.height - handle_h) * 0.5).max(0.0);
        let handle_w = if hovered {
            PROMPT_HANDLE_HOVER_WIDTH
        } else {
            PROMPT_HANDLE_WIDTH
        };
        let rest_bg = mix_hsla(theme.bg, theme.floating, 0.84, 0.94);
        let bg = if hovered { theme.floating } else { rest_bg };
        let border_col = if hovered {
            theme.brand.opacity(0.42)
        } else {
            theme.line
        };
        let chev_col = if hovered {
            theme.brand
        } else {
            theme.text_faint
        };
        let num_col = if hovered {
            theme.brand
        } else {
            theme.text_ghost
        };
        let tooltip_label = format!("{active_turn_num} / {total_turns}");
        let click_shell = props.shell.clone();

        let handle = div()
            .id("prompt-nav-edge-handle")
            .absolute()
            .right_0()
            .top(px(handle_top))
            .w(px(handle_w))
            .h(px(handle_h))
            .rounded_l(px(PROMPT_HANDLE_RADIUS))
            .bg(bg)
            .border_t_1()
            .border_b_1()
            .border_l_1()
            .border_color(border_col)
            .shadow(theme.sh_xs.clone())
            .cursor_pointer()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .tooltip(move |window, cx| Tooltip::new(tooltip_label.clone()).build(window, cx))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                gpui_base::GlobalState::suppress_text_selection(cx);
                cx.stop_propagation();
            })
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                let _ = click_shell.update(cx, |shell, cx| {
                    shell.open_prompt_navigator(false, None, cx);
                });
            })
            .when(has_pending_attention, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(7.))
                        .size(px(4.))
                        .rounded_full()
                        .bg(theme.caution),
                )
            })
            .child(
                svg()
                    .path(IconName::ChevronLeft.path())
                    .size(px(12.))
                    .flex_shrink_0()
                    .text_color(chev_col),
            )
            .child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(px(9.5))
                    .line_height(px(10.))
                    .text_color(num_col)
                    .child(active_turn_num.to_string()),
            )
            .into_any_element();

        return Some(PromptNavigatorOverlays {
            preview_card: None,
            main_element: handle,
        });
    }

    // ========================================================================
    // 2. Expanded State: Zero-Dead-Seam Unified Hover Container + Virtual List
    // ========================================================================
    let pinned = props.nav_state.pinned;
    let filtered_len = props.nav_state.filter_cache.filtered_len();
    let has_query = !props.nav_state.query.trim().is_empty();
    let show_to_bottom = props.nav_state.show_scroll_to_bottom && filtered_len > 0;

    // Resolve live vertical center of previewed row (tracks scroll smoothly).
    let live_preview_vp_y = props
        .nav_state
        .focused_pool_idx
        .and_then(|pool_ix| props.nav_state.list_state.bounds_for_item(pool_ix))
        .map(|b| f32::from(b.top()) - vp.top + f32::from(b.size.height) * 0.5)
        .or(props.nav_state.preview_anchor_vp_y)
        .unwrap_or(vp.height * 0.5);

    let preview_anchor = props
        .nav_state
        .preview_anchor_idx
        .and_then(|ix| props.anchors.get(ix).map(|a| (ix, a)));

    let effective_min_preview_top = if props.preview_top_clearance_px.is_finite() {
        PROMPT_DRAWER_VERTICAL_INSET.max(props.preview_top_clearance_px)
    } else {
        PROMPT_DRAWER_VERTICAL_INSET
    };
    let max_preview_h = PROMPT_PREVIEW_MAX_HEIGHT
        .min((vp.height - effective_min_preview_top - PROMPT_DRAWER_VERTICAL_INSET).max(120.0));
    let preview_est_h = preview_anchor
        .map(|(anchor_ix, anchor)| {
            let loaded_item = props
                .anchor_raw_indices
                .and_then(|indices| indices.get(anchor_ix).copied().flatten())
                .and_then(|raw_ix| props.thread.transcript.get(raw_ix))
                .filter(|item| item.id() == anchor.item_id);
            estimate_preview_card_height(anchor, loaded_item, max_preview_h)
        })
        .unwrap_or(PROMPT_PREVIEW_DEFAULT_HEIGHT);

    let geom = PromptNavigatorGeometry::compute_with_top_clearance(
        vp,
        preview_anchor.map(|_| (live_preview_vp_y, preview_est_h)),
        None,
        props.preview_top_clearance_px,
    )?;

    let drawer_w = geom.drawer_visual_rect.width();
    let has_preview_card = geom.preview_rect.is_some() && preview_anchor.is_some();

    // 2a. Left Free Preview Card (Zero Noise: #num + time + full Wish Slip + clickable images).
    let preview_card = if let (Some(pv_rect), Some((preview_anchor_ix, anchor))) =
        (geom.preview_rect, preview_anchor)
    {
        let loaded_item = props
            .anchor_raw_indices
            .and_then(|indices| indices.get(preview_anchor_ix).copied().flatten())
            .and_then(|raw_ix| props.thread.transcript.get(raw_ix))
            .filter(|item| item.id() == anchor.item_id);
        let pv_top_local = (pv_rect.top - vp.top).max(effective_min_preview_top);
        let pv_right_offset = PROMPT_DRAWER_RIGHT_INSET + drawer_w + PROMPT_PREVIEW_GAP;
        let pv_w = pv_rect.width();
        let painted_bounds_cell = props.nav_state.painted_preview_bounds.clone();

        Some(render_free_preview_card(
            &theme,
            anchor,
            loaded_item,
            pv_top_local,
            pv_right_offset,
            pv_w,
            max_preview_h,
            painted_bounds_cell,
            props.shell.clone(),
            cx,
        ))
    } else {
        props.nav_state.clear_painted_preview_bounds();
        None
    };

    // 2b. Single Minimal Top Bar: Search input + hit count (only when querying) + Pin icon button.
    let search_focused = props.search_input.read(cx).focus_handle(cx).is_focused(window);
    let clear_shell = props.shell.clone();
    let pin_shell = props.shell.clone();
    let pin_tooltip = if pinned { "取消固定" } else { "固定" };

    let top_bar = div()
        .w_full()
        .flex_shrink_0()
        .px(px(9.))
        .py(px(8.))
        .border_b_1()
        .border_color(theme.line)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .id("prompt-nav-search-box")
                .flex_1()
                .min_w(px(0.))
                .h(px(30.))
                .px(px(8.))
                .rounded(px(7.))
                .bg(theme.inset)
                .border_1()
                .border_color(if search_focused {
                    theme.brand.opacity(0.42)
                } else {
                    theme.line
                })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(
                    svg()
                        .path(IconName::Search.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_ghost),
                )
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        Input::new(props.search_input)
                            .appearance(false)
                            .bordered(false)
                            .text_size(px(theme.typo.ui_sm_size)),
                    ),
                )
                .when(has_query, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(10.5))
                            .text_color(theme.brand)
                            .child(filtered_len.to_string()),
                    )
                    .child(
                        div()
                            .id("btn-prompt-nav-search-clear")
                            .flex_shrink_0()
                            .size(px(17.))
                            .rounded_full()
                            .bg(theme.hover)
                            .hover(|s| s.bg(theme.active))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                gpui_base::GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                            })
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                let _ = clear_shell.update(cx, |shell, cx| {
                                    shell.clear_prompt_nav_search(window, cx);
                                });
                            })
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(10.))
                                    .text_color(theme.text_muted),
                            ),
                    )
                }),
        )
        .child(
            div()
                .id("btn-prompt-nav-pin")
                .flex_shrink_0()
                .size(px(30.))
                .rounded(px(7.))
                .cursor_pointer()
                .border_1()
                .when(pinned, |el| {
                    el.bg(theme.accent_soft)
                        .border_color(theme.brand.opacity(0.36))
                })
                .when(!pinned, |el| {
                    el.border_color(gpui::transparent_black())
                        .hover(|s| s.bg(theme.hover).border_color(theme.line))
                })
                .active(|s| s.bg(theme.active))
                .flex()
                .items_center()
                .justify_center()
                .tooltip(move |window, cx| Tooltip::new(pin_tooltip).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    gpui_base::GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = pin_shell.update(cx, |shell, cx| {
                        shell.toggle_prompt_nav_pinned(cx);
                    });
                })
                .child(
                    svg()
                        .path(IconName::Pin.path())
                        .size(px(14.))
                        .text_color(if pinned {
                            theme.brand
                        } else {
                            theme.text_faint
                        }),
                ),
        );

    // 2c. Strictly Virtualized Continuous List Body (`gpui::list`, zero off-screen rendering).
    let list_shell = props.shell.clone();
    let list_state = props.nav_state.list_state.clone();
    let vp_top = vp.top;
    let to_bottom_shell = props.shell.clone();

    let list_body = div()
        .relative()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .flex()
        .flex_col()
        .when(filtered_len == 0, |col| {
            col.child(
                div()
                    .w_full()
                    .py(px(40.))
                    .px(px(16.))
                    .flex()
                    .justify_center()
                    .text_size(px(theme.typo.ui_sm_size))
                    .text_color(theme.text_ghost)
                    .child("无匹配提问"),
            )
        })
        .when(filtered_len > 0, |col| {
            col.child(
                list(list_state, move |pool_ix, _window, cx| {
                    let Some(shell_entity) = list_shell.upgrade() else {
                        return div().into_any_element();
                    };
                    let row_theme = cx.global::<GpuiTheme>().clone();
                    let row_snapshot = shell_entity.update(cx, |shell, _cx| {
                        let nav = shell.prompt_navigator_state();
                        let anchor_ix = nav.filter_cache.anchor_index_at(pool_ix)?;
                        let entry = nav.filter_cache.entry_at_anchor(anchor_ix)?.clone();
                        let anchor = shell.cached_prompt_anchors().get(anchor_ix)?.clone();
                        let is_focused = nav.focused_pool_idx == Some(pool_ix);
                        let is_previewing = nav.preview_anchor_idx == Some(anchor_ix);
                        let raw_ix = shell.cached_prompt_anchor_raw_index(anchor_ix);

                        let mut mini_thumbs: Vec<Option<Arc<Image>>> = Vec::new();
                        if entry.image_count > 0
                            && let Some(raw_ix) = raw_ix
                            && let Some(TranscriptItem::UserMessage { images, .. }) = shell
                                .store()
                                .active_display_thread()
                                .and_then(|t| t.transcript.get(raw_ix))
                        {
                            let imgs_slice: Vec<ImageAttachment> =
                                images.iter().take(3).cloned().collect();
                            for att in &imgs_slice {
                                mini_thumbs.push(shell.ensure_thread_thumbnail(att));
                            }
                        }

                        Some((anchor_ix, entry, anchor, is_focused, is_previewing, mini_thumbs))
                    });

                    let Some((anchor_ix, entry, anchor, is_focused, is_previewing, mini_thumbs)) =
                        row_snapshot
                    else {
                        return div().into_any_element();
                    };

                    let is_current = active_anchor_index == Some(anchor_ix);
                    let row_h = if entry.has_media_row {
                        PROMPT_NAV_ROW_HEIGHT_MEDIA
                    } else {
                        PROMPT_NAV_ROW_HEIGHT_TEXT
                    };
                    let hover_shell = list_shell.clone();
                    let click_shell = list_shell.clone();

                    div()
                        .w_full()
                        .px(px(6.))
                        .pb(px(3.))
                        .child(
                            div()
                                .id(("prompt-nav-item", anchor_ix))
                                .relative()
                                .w_full()
                                .h(px(row_h))
                                .pl(px(11.))
                                .pr(px(9.))
                                .py(px(7.))
                                .rounded(px(7.))
                                .border_1()
                                .overflow_hidden()
                                .cursor_pointer()
                                .when(is_current, |el| {
                                    el.bg(row_theme.accent_soft.opacity(0.72))
                                        .border_color(row_theme.brand.opacity(0.28))
                                })
                                .when(!is_current && is_focused, |el| {
                                    el.bg(row_theme.hover)
                                        .border_color(row_theme.brand.opacity(0.36))
                                })
                                .when(!is_current && !is_focused, |el| {
                                    el.border_color(gpui::transparent_black())
                                        .hover(|s| s.bg(row_theme.hover).border_color(row_theme.line))
                                })
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .on_mouse_move(move |event: &MouseMoveEvent, _window, cx| {
                                    let ev_vp_y = f32::from(event.position.y) - vp_top;
                                    let _ = hover_shell.update(cx, |shell, cx| {
                                        shell.on_prompt_nav_row_hover(
                                            pool_ix,
                                            anchor_ix,
                                            ev_vp_y,
                                            cx,
                                        );
                                    });
                                })
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    gpui_base::GlobalState::suppress_text_selection(cx);
                                    cx.stop_propagation();
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = click_shell.update(cx, |shell, cx| {
                                        shell.jump_to_prompt_nav_anchor_index(anchor_ix, cx);
                                    });
                                })
                                // Subtle left brand indicator bar on current/previewing item
                                .when(is_current || is_previewing, |el| {
                                    el.child(
                                        div()
                                            .absolute()
                                            .left_0()
                                            .top(px(8.))
                                            .bottom(px(8.))
                                            .w(px(2.5))
                                            .rounded_r(px(3.))
                                            .bg(row_theme.brand),
                                    )
                                })
                                // Row header: `#turn` + `time` ONLY
                                .child(
                                    div()
                                        .w_full()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(7.))
                                        .font(row_theme.fonts.mono_font.clone())
                                        .font_features(row_theme.tabular_nums())
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .line_height(px(15.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(if is_current || is_previewing {
                                                    row_theme.brand
                                                } else {
                                                    row_theme.text_muted
                                                })
                                                .child(format!("#{}", anchor.turn_index)),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .line_height(px(15.))
                                                .text_color(row_theme.text_ghost)
                                                .child(anchor.timestamp),
                                        ),
                                )
                                // Digest: 1 line when media row present, up to 2 lines otherwise
                                .child(
                                    div()
                                        .w_full()
                                        .text_size(px(12.5))
                                        .line_height(px(18.5))
                                        .text_color(row_theme.text)
                                        .overflow_hidden()
                                        .when(entry.has_media_row, |el| el.truncate())
                                        .when(!entry.has_media_row, |el| el.line_clamp(2))
                                        .child(entry.summary.clone()),
                                )
                                // Optional restrained micro media/attachment row
                                .when(entry.has_media_row, |el| {
                                    el.child(render_prompt_row_media_strip(
                                        &row_theme,
                                        &entry,
                                        &mini_thumbs,
                                    ))
                                }),
                        )
                        .into_any_element()
                })
                .size_full()
                .pt(px(5.))
                .pb(px(5.)),
            )
        })
        // Minimal `↓` scroll-to-bottom button (strictly visible ONLY when away from newest)
        .when(show_to_bottom, |col| {
            col.child(
                div()
                    .id("btn-prompt-nav-to-bottom")
                    .absolute()
                    .right(px(12.))
                    .bottom(px(12.))
                    .size(px(28.))
                    .rounded_full()
                    .bg(theme.floating)
                    .border_1()
                    .border_color(theme.brand.opacity(0.42))
                    .shadow(theme.sh_floating.clone())
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.accent_soft).border_color(theme.brand))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(|window, cx| Tooltip::new("回到底部最新").build(window, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        gpui_base::GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = to_bottom_shell.update(cx, |shell, cx| {
                            shell.scroll_prompt_nav_to_bottom(cx);
                        });
                    })
                    .child(
                        svg()
                            .path(IconName::ArrowDown.path())
                            .size(px(14.))
                            .text_color(theme.brand),
                    ),
            )
        });

    // 2d. Outer Zero-Dead-Seam Unified Hover Wrapper:
    //     Flush `.right_0()` with right visual gap inside `.pr(px(PROMPT_DRAWER_RIGHT_INSET))`,
    //     plus invisible left bridge `.pl(px(PROMPT_PREVIEW_GAP))` when preview card is shown!
    let outside_shell = props.shell.clone();
    let wrapper_w = drawer_w
        + PROMPT_DRAWER_RIGHT_INSET
        + if has_preview_card {
            PROMPT_PREVIEW_GAP
        } else {
            0.0
        };

    let drawer_shell = div()
        .id("prompt-nav-drawer-hover-zone")
        .absolute()
        .right_0()
        .top(px(PROMPT_DRAWER_VERTICAL_INSET))
        .bottom(px(PROMPT_DRAWER_VERTICAL_INSET))
        .w(px(wrapper_w))
        .pr(px(PROMPT_DRAWER_RIGHT_INSET))
        .when(has_preview_card, |el| el.pl(px(PROMPT_PREVIEW_GAP)))
        .flex()
        .flex_col()
        .on_mouse_down_out(move |event: &MouseDownEvent, window, cx| {
            let pos = event.position;
            let _ = outside_shell.update(cx, |shell, cx| {
                shell.on_prompt_nav_mouse_down_out(pos, window, cx);
            });
        })
        .child(
            div()
                .id("prompt-nav-drawer")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .rounded(px(12.))
                .bg(theme.floating)
                .border_1()
                .border_color(if pinned {
                    theme.brand.opacity(0.42)
                } else {
                    theme.line_strong
                })
                .shadow(theme.sh_drawer.clone())
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_scroll(|_, _, cx| {
                    cx.stop_propagation();
                })
                .child(top_bar)
                .child(list_body),
        )
        .into_any_element();

    Some(PromptNavigatorOverlays {
        preview_card,
        main_element: drawer_shell,
    })
}

fn render_prompt_row_media_strip(
    theme: &GpuiTheme,
    entry: &PromptSearchEntry,
    mini_thumbs: &[Option<Arc<Image>>],
) -> AnyElement {
    let loaded_thumbs_available = mini_thumbs.iter().any(Option::is_some);
    let show_unloaded_image_badge =
        entry.image_count == 0 && entry.glyph_kind == PromptAnchorGlyphKind::Image;
    let show_unloaded_file_badge =
        entry.file_count == 0 && entry.glyph_kind == PromptAnchorGlyphKind::File;
    let show_unloaded_ann_badge =
        entry.annotation_count == 0 && entry.glyph_kind == PromptAnchorGlyphKind::Annotation;

    let mut row = div()
        .w_full()
        .h(px(19.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.));

    if entry.image_count > 0 && loaded_thumbs_available {
        let mut thumbs_group = div().flex().flex_row().items_center().gap(px(3.));
        for thumb_opt in mini_thumbs.iter().take(3) {
            if let Some(thumb) = thumb_opt {
                thumbs_group = thumbs_group.child(
                    div()
                        .w(px(26.))
                        .h(px(17.))
                        .rounded(px(3.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(theme.line_strong)
                        .bg(theme.inset)
                        .flex_shrink_0()
                        .child(
                            img(thumb.clone())
                                .w(px(26.))
                                .h(px(17.))
                                .object_fit(ObjectFit::Cover),
                        ),
                );
            }
        }
        if entry.image_count > 3 {
            thumbs_group = thumbs_group.child(
                div()
                    .px(px(4.))
                    .h(px(17.))
                    .rounded(px(3.))
                    .bg(theme.accent_soft)
                    .border_1()
                    .border_color(theme.brand.opacity(0.28))
                    .font(theme.fonts.mono_font.clone())
                    .text_size(px(10.))
                    .text_color(theme.brand)
                    .flex()
                    .items_center()
                    .child(format!("+{}", entry.image_count - 3)),
            );
        }
        row = row.child(thumbs_group);
    } else if entry.image_count > 0 || show_unloaded_image_badge {
        row = row.child(render_micro_icon_badge(
            theme,
            IconName::Image,
            (entry.image_count > 0).then(|| entry.image_count.to_string()),
            false,
        ));
    }

    if entry.file_count > 0 || show_unloaded_file_badge {
        row = row.child(render_micro_icon_badge(
            theme,
            IconName::FileText,
            (entry.file_count > 0).then(|| entry.file_count.to_string()),
            false,
        ));
    }

    if entry.annotation_count > 0 || show_unloaded_ann_badge {
        row = row.child(render_micro_icon_badge(
            theme,
            IconName::Pencil,
            (entry.annotation_count > 0).then(|| entry.annotation_count.to_string()),
            true,
        ));
    }

    row.into_any_element()
}

fn render_micro_icon_badge(
    theme: &GpuiTheme,
    icon: IconName,
    count_label: Option<String>,
    amber: bool,
) -> AnyElement {
    let (fg, bg, border) = if amber {
        (
            theme.annotation_amber_ink(),
            theme.annotation_amber_soft(),
            theme.annotation_amber_line(),
        )
    } else {
        (theme.text_faint, theme.inset, theme.line)
    };
    div()
        .h(px(17.))
        .px(px(5.))
        .rounded(px(4.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(3.))
        .child(svg().path(icon.path()).size(px(10.5)).text_color(fg))
        .when_some(count_label, |el, count| {
            el.child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .font_features(theme.tabular_nums())
                    .text_size(px(10.))
                    .line_height(px(12.))
                    .text_color(fg)
                    .child(count),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_free_preview_card(
    theme: &GpuiTheme,
    anchor: &ThreadPromptAnchor,
    loaded_item: Option<&TranscriptItem>,
    top_local: f32,
    right_offset: f32,
    width: f32,
    max_height: f32,
    painted_bounds_cell: Rc<Cell<Option<Bounds<Pixels>>>>,
    shell: WeakEntity<WorkbenchShell>,
    cx: &mut Context<WorkbenchShell>,
) -> AnyElement {
    let slip = theme.wish_slip_colors();

    let (body_text, annotations, images, trailing_files, references): (
        String,
        Vec<DraftAnnotation>,
        Vec<ImageAttachment>,
        Vec<FilePathAttachment>,
        Vec<ThreadReference>,
    ) = if let Some(TranscriptItem::UserMessage {
        content,
        references,
        annotations,
        images,
        ..
    }) = loaded_item
    {
        let (display_content, effective_anns) =
            resolve_display_user_message_annotations(content, annotations);
        let (body, files) = split_trailing_file_paths(&display_content);
        (
            body.trim().to_string(),
            effective_anns,
            images.clone(),
            files,
            references.clone(),
        )
    } else {
        (
            resolve_prompt_anchor_summary(anchor, None),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
    };

    // Lazily fetch thumbnails ONLY for this single currently previewed prompt.
    let mut preview_thumbs: Vec<Option<Arc<Image>>> = Vec::with_capacity(images.len());
    if !images.is_empty()
        && let Some(shell_entity) = shell.upgrade()
    {
        shell_entity.update(cx, |this, _| {
            for att in &images {
                preview_thumbs.push(this.ensure_thread_thumbnail(att));
            }
        });
    }

    let has_body = !body_text.is_empty();
    let has_images = !images.is_empty();
    let has_anns = !annotations.is_empty();
    let has_chips = !trailing_files.is_empty() || !references.is_empty();
    let media_only = !has_body && !has_anns && !has_chips && has_images;
    let fallback_summary = (!has_body && !has_anns && !has_images && !has_chips)
        .then(|| resolve_prompt_anchor_summary(anchor, loaded_item));

    let amber = theme.annotation_amber();
    let amber_ink = theme.annotation_amber_ink();
    let amber_soft = theme.annotation_amber_soft();
    let amber_line = theme.annotation_amber_line();

    let mut slip_card = div()
        .relative()
        .w_full()
        .when(media_only, |el| el.p(px(7.)).pr(px(10.)))
        .when(!media_only, |el| el.px(px(13.)).py(px(10.)))
        .rounded_tl(px(12.))
        .rounded_tr(px(12.))
        .rounded_br(px(4.))
        .rounded_bl(px(12.))
        .bg(slip.bg)
        .border_1()
        .border_color(slip.border)
        .shadow(theme.sh_xs.clone())
        .flex()
        .flex_col()
        .gap(px(8.))
        // Subtle warm right-edge Wish Slip ribbon
        .child(
            div()
                .absolute()
                .right_0()
                .top(px(10.))
                .bottom(px(10.))
                .w(px(3.))
                .rounded_l(px(3.))
                .bg(slip.ribbon),
        );

    // Annotations (clean expanded quote + note cards)
    if has_anns {
        let mut ann_col = div().w_full().flex().flex_col().gap(px(6.));
        for (idx, ann) in annotations.iter().enumerate() {
            let quote = ann.quote.trim().to_string();
            let note = ann.note.trim().to_string();
            ann_col = ann_col.child(
                div()
                    .w_full()
                    .px(px(9.))
                    .py(px(6.))
                    .rounded(px(6.))
                    .bg(amber_soft)
                    .border_1()
                    .border_color(amber_line)
                    .border_l_2()
                    .border_color(amber)
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .when(!quote.is_empty(), |card| {
                        card.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_start()
                                .gap(px(6.))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.))
                                        .rounded(px(4.))
                                        .bg(amber_soft)
                                        .border_1()
                                        .border_color(amber_line)
                                        .font(theme.fonts.mono_font.clone())
                                        .text_size(px(10.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(amber_ink)
                                        .child((idx + 1).to_string()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .text_size(px(12.))
                                        .line_height(px(17.5))
                                        .text_color(theme.text_muted)
                                        .child(quote),
                                ),
                        )
                    })
                    .when(!note.is_empty(), |card| {
                        card.child(
                            div()
                                .w_full()
                                .text_size(px(13.))
                                .line_height(px(20.))
                                .text_color(theme.text)
                                .child(note),
                        )
                    }),
            );
        }
        slip_card = slip_card.child(ann_col);
    }

    // Multi-image thumbnail grid (clicking opens existing Lightbox)
    if has_images {
        let single = images.len() == 1;
        let inner_w = (width - 48.0).max(160.0);
        let (thumb_w, thumb_h) = if single {
            (inner_w, (inner_w * 0.56).clamp(110.0, 196.0))
        } else {
            let cell_w = ((inner_w - 6.0) * 0.5).clamp(80.0, 176.0);
            (cell_w, (cell_w * 0.62).clamp(64.0, 114.0))
        };

        let mut grid = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(6.));
        for (idx, att) in images.iter().enumerate() {
            let thumb = preview_thumbs.get(idx).and_then(|t| t.clone());
            let name = att.display_name();
            let tooltip_text = format!("{name} · {}×{} · {}", att.width, att.height, att.format_size());
            let att_click = att.clone();
            let lb_shell = shell.clone();

            grid = grid.child(
                div()
                    .id(SharedString::from(format!(
                        "prompt-nav-pv-img-{}-{}",
                        anchor.item_id, idx
                    )))
                    .relative()
                    .w(px(thumb_w))
                    .h(px(thumb_h))
                    .rounded(px(7.))
                    .overflow_hidden()
                    .bg(theme.inset)
                    .border_1()
                    .border_color(theme.line_strong)
                    .hover(|s| s.border_color(theme.brand))
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        gpui_base::GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let _ = lb_shell.update(cx, |shell, cx| {
                            shell.preview_prompt_image(att_click.clone(), window, cx);
                        });
                    })
                    .child(match thumb {
                        Some(image_arc) => img(image_arc)
                            .w(px(thumb_w))
                            .h(px(thumb_h))
                            .object_fit(ObjectFit::Cover)
                            .into_any_element(),
                        None => div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap(px(4.))
                            .child(
                                svg()
                                    .path(IconName::Image.path())
                                    .size(px(16.))
                                    .text_color(theme.text_faint),
                            )
                            .child(
                                div()
                                    .px(px(6.))
                                    .text_size(px(10.5))
                                    .text_color(theme.text_faint)
                                    .truncate()
                                    .child(name.clone()),
                            )
                            .into_any_element(),
                    })
                    .child(
                        div()
                            .absolute()
                            .left(px(5.))
                            .bottom(px(5.))
                            .max_w(px((thumb_w - 10.).max(40.)))
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(gpui::rgba(0x0c0d10b8))
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(10.))
                            .text_color(gpui::rgb(0xf2f2f4))
                            .truncate()
                            .child(name),
                    ),
            );
        }
        slip_card = slip_card.child(grid);
    }

    // Full expanded prompt body text
    if has_body {
        slip_card = slip_card.child(
            div()
                .w_full()
                .text_size(px(13.5))
                .line_height(px(21.5))
                .text_color(theme.text)
                .child(body_text),
        );
    } else if let Some(summary) = fallback_summary {
        slip_card = slip_card.child(
            div()
                .w_full()
                .text_size(px(13.5))
                .line_height(px(21.5))
                .text_color(theme.text)
                .child(summary),
        );
    }

    // File & thread reference capsules
    if has_chips {
        if has_body || has_images || has_anns {
            slip_card = slip_card.child(div().w_full().h(px(1.)).bg(slip.divider));
        }
        let mut chips = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(5.));
        for file in &trailing_files {
            let icon = if file.is_dir {
                IconName::Folder
            } else {
                IconName::FileText
            };
            chips = chips.child(
                div()
                    .h(px(24.))
                    .px(px(7.))
                    .rounded(px(4.))
                    .bg(slip.chip_bg)
                    .border_1()
                    .border_color(slip.chip_border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        svg()
                            .path(icon.path())
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(theme.brand),
                    )
                    .child(
                        div()
                            .max_w(px(260.))
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(file.display_name()),
                    ),
            );
        }
        for reference in &references {
            chips = chips.child(
                div()
                    .h(px(24.))
                    .px(px(7.))
                    .rounded(px(4.))
                    .bg(slip.chip_bg)
                    .border_1()
                    .border_color(slip.chip_border)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        svg()
                            .path(IconName::Link.path())
                            .size(px(11.5))
                            .flex_shrink_0()
                            .text_color(theme.brand),
                    )
                    .child(
                        div()
                            .max_w(px(240.))
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(reference.title.clone()),
                    ),
            );
        }
        slip_card = slip_card.child(chips);
    }

    // Zero-paint prepaint bounds tracker so pointer hit-testing matches the exact rendered card.
    let bounds_tracker = canvas(
        move |bounds, _, _| {
            painted_bounds_cell.set(Some(bounds));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0();

    div()
        .id("prompt-nav-preview-card")
        .absolute()
        .top(px(top_local))
        .right(px(right_offset))
        .w(px(width))
        .max_h(px(max_height))
        .rounded(px(12.))
        .bg(theme.floating)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_drawer.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_scroll(|_, _, cx| {
            cx.stop_propagation();
        })
        .child(bounds_tracker)
        // Zero-noise preview header: `#turn` + `time` ONLY
        .child(
            div()
                .w_full()
                .flex_shrink_0()
                .px(px(12.))
                .pt(px(8.))
                .pb(px(6.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .font(theme.fonts.mono_font.clone())
                .font_features(theme.tabular_nums())
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.brand)
                        .child(format!("#{}", anchor.turn_index)),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme.text_ghost)
                        .child(anchor.timestamp.clone()),
                ),
        )
        .child(
            div()
                .id("prompt-nav-preview-body")
                .flex_1()
                .min_h(px(0.))
                .overflow_y_scroll()
                .px(px(10.))
                .pb(px(10.))
                .child(slip_card),
        )
        .into_any_element()
}

// ============================================================================
// Retained WO-060 Layout Helpers (Test Coverage Compatibility)
// ============================================================================

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactTickSlot {
    pub anchor_index: usize,
    pub row_top: f32,
    pub row_height: f32,
    pub center_y: f32,
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::rgb;
    use workbench_core::model::{
        DraftAnnotation, HarnessKind, ImageAttachment, ThreadReference, ThreadRunState,
        TurnMetrics, WorkbenchStore, build_prompt_anchors_from_items,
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

    // ========================================================================
    // WO-185 Unit Tests
    // ========================================================================

    #[test]
    fn wo185_anti_jitter_unified_hot_zone_covers_right_edge_handle_and_preview_bridge() {
        for (vp_left, vp_top, vp_w, vp_h) in [
            (240.0_f32, 44.0_f32, 1160.0_f32, 760.0_f32),
            (0.0, 44.0, 960.0, 620.0),
            (200.0, 80.0, 780.0, 520.0),
        ] {
            let vp = ViewportRect {
                left: vp_left,
                top: vp_top,
                width: vp_w,
                height: vp_h,
            };
            let geom = PromptNavigatorGeometry::compute(vp, Some((vp_h * 0.5, 240.0)), None)
                .expect("geometry must be valid");
            let right_edge = vp.right();

            // 1. Handle sits flush against `right: 0`, and expanded hot zone ALSO reaches `right: 0`.
            assert_eq!(geom.handle_rect.right, right_edge);
            assert_eq!(geom.handle_hover_rect.right, right_edge);
            assert_eq!(geom.drawer_hot_rect.right, right_edge);
            assert!(
                geom.drawer_visual_rect.right < right_edge,
                "visual drawer still keeps right breathing inset inside outer hover wrapper"
            );

            // 2. Every single point inside the collapsed handle (including exact `x = right_edge`
            //    and the entire 12px visual gap `[right_edge - 12, right_edge]`) MUST be 100%
            //    inside the expanded unified hot zone — ZERO dead seam!
            let sample_xs = [
                right_edge,
                right_edge - 0.5,
                right_edge - 6.0,
                right_edge - PROMPT_DRAWER_RIGHT_INSET,
                right_edge - PROMPT_HANDLE_WIDTH,
                right_edge - PROMPT_HANDLE_HOVER_WIDTH,
            ];
            let sample_ys = [
                geom.handle_rect.top,
                (geom.handle_rect.top + geom.handle_rect.bottom) * 0.5,
                geom.handle_rect.bottom,
            ];
            for &x in &sample_xs {
                for &y in &sample_ys {
                    assert!(
                        geom.contains_expanded_point(x, y),
                        "anti-jitter invariant violated at ({x}, {y}) for vp={vp:?}: handle point fell outside expanded zone"
                    );
                }
            }

            // 3. Bridge between drawer and preview card has ZERO seam across horizontal & diagonal moves.
            let pv = geom.preview_rect.expect("preview card fits on this viewport");
            let bridge = geom.bridge_rect.expect("bridge exists when preview shown");
            assert_eq!(bridge.left, pv.right);
            assert_eq!(bridge.right, geom.drawer_visual_rect.left);
            for step in 0..=12 {
                let x = pv.right + (bridge.width() * step as f32 / 12.0);
                for &y in &[geom.drawer_hot_rect.top + 4.0, (pv.top + pv.bottom) * 0.5, geom.drawer_hot_rect.bottom - 4.0] {
                    assert!(
                        geom.contains_expanded_point(x, y),
                        "bridge dead seam at ({x}, {y}) between preview={pv:?} and drawer={:?}",
                        geom.drawer_visual_rect
                    );
                }
            }
            // Preview card interior itself stays inside unified hot zone.
            assert!(geom.contains_expanded_point(
                (pv.left + pv.right) * 0.5,
                (pv.top + pv.bottom) * 0.5,
            ));
            // Strictly outside left of preview card exits hot zone.
            assert!(!geom.contains_expanded_point(pv.left - 1.0, (pv.top + pv.bottom) * 0.5));
        }

        // 4. End-to-end stationary cursor anti-jitter trace at exact `x = right_edge`:
        //    Hover handle -> 140ms timer opens panel -> stationary mouse keeps firing move events
        //    at `x = right_edge` -> MUST NEVER arm hover-close or flicker!
        let vp = ViewportRect {
            left: 220.0,
            top: 44.0,
            width: 1180.0,
            height: 760.0,
        };
        let stationary_x = vp.right();
        let stationary_y = vp.top + vp.height * 0.5;
        let mut nav = PromptNavigatorState::default();

        let action = nav.on_pointer_move(vp, stationary_x, stationary_y, false);
        let open_token = match action {
            PromptNavPointerAction::ArmHoverOpen { token } => token,
            other => panic!("expected ArmHoverOpen at right_edge, got {other:?}"),
        };
        assert!(nav.on_hover_open_timer_fired(open_token));
        assert!(nav.is_open());

        for _ in 0..20 {
            let after_open = nav.on_pointer_move(vp, stationary_x, stationary_y, false);
            assert_eq!(
                after_open,
                PromptNavPointerAction::Noop,
                "stationary cursor at x=right_edge must never arm close or jitter"
            );
            assert!(!nav.hover_close_pending);
            assert!(nav.is_open());
        }
    }

    #[test]
    fn wo185_full_prompt_search_penetration_and_media_fallback_summaries() {
        let items = vec![
            (
                1,
                TranscriptItem::user("u-1", "排查 GPUI 渲染管线掉帧", "09:00"),
            ),
            (
                2,
                TranscriptItem::user("u-2", "/skill:workorder 检查工单队列", "09:05"),
            ),
            (
                3,
                TranscriptItem::user_with_attachments(
                    "u-3",
                    "",
                    "09:10",
                    Vec::new(),
                    vec![DraftAnnotation::new(
                        "ann-1",
                        "a-2",
                        0..12,
                        "统一热区必须覆盖到 right: 0",
                        "批注重点：绝不能出现抖动死缝",
                    )],
                ),
            ),
            (
                4,
                TranscriptItem::user_with_media(
                    "u-4",
                    "",
                    "09:15",
                    Vec::new(),
                    Vec::new(),
                    vec![
                        sample_image(Some("flamegraph-atlas-leak.png"), "shot-1.png"),
                        sample_image(Some("porcelain-contrast.png"), "shot-2.png"),
                    ],
                ),
            ),
            (
                5,
                TranscriptItem::user(
                    "u-5",
                    "C:\\repo\\crates\\app\\src\\prompt_navigator.rs\nC:\\repo\\scroll-trace.log",
                    "09:20",
                ),
            ),
            (6, TranscriptItem::user("u-6", "   \n  ", "09:25")),
        ];

        let transcript: Vec<TranscriptItem> = items.iter().map(|(_, it)| it.clone()).collect();
        let anchors = build_prompt_anchors_from_items(items.iter().map(|(s, it)| (*s, it)));
        let raw_indices: Vec<Option<usize>> = (0..transcript.len()).map(Some).collect();

        let mut cache = PromptCollectionFilterCache::default();
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, ""));
        assert_eq!(cache.filtered_len(), 6);
        assert_eq!(cache.entries_rebuild_count(), 1);
        assert_eq!(cache.filter_rebuild_count(), 1);

        // Non-text pure-attachment & empty prompts NEVER emit `（无文本提问）`.
        for pool_ix in 0..cache.filtered_len() {
            let entry = cache.entry_at_pool(pool_ix).expect("entry exists");
            assert!(!entry.summary.trim().is_empty());
            assert!(
                !entry.summary.contains("无文本提问"),
                "prompt #{} leaked legacy placeholder: {}",
                entry.turn_index,
                entry.summary
            );
        }
        assert!(cache.entry_at_anchor(3).unwrap().summary.contains("flamegraph-atlas-leak.png"));
        assert_eq!(cache.entry_at_anchor(3).unwrap().image_count, 2);
        assert!(cache.entry_at_anchor(4).unwrap().summary.contains("prompt_navigator.rs"));
        assert_eq!(cache.entry_at_anchor(4).unwrap().file_count, 2);
        assert_eq!(cache.entry_at_anchor(5).unwrap().summary, "第 #6 轮提问");

        // Steady-state O(1) cache hit with same `(revision, query)` performs zero rebuilds.
        for _ in 0..10 {
            assert!(!cache.sync(1, &anchors, &raw_indices, &transcript, ""));
        }
        assert_eq!(cache.entries_rebuild_count(), 1);
        assert_eq!(cache.filter_rebuild_count(), 1);

        // Penetrate body text (case-insensitive)
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, "gpui 掉帧"));
        assert_eq!(cache.filtered_len(), 1);
        assert_eq!(cache.anchor_index_at(0), Some(0));

        // Penetrate `/skill`
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, "/skill:workorder"));
        assert_eq!(cache.filtered_len(), 1);
        assert_eq!(cache.anchor_index_at(0), Some(1));

        // Penetrate annotation quote AND annotation note
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, "抖动死缝"));
        assert_eq!(cache.filtered_len(), 1);
        assert_eq!(cache.anchor_index_at(0), Some(2));
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, "right: 0"));
        assert_eq!(cache.filtered_len(), 1);
        assert_eq!(cache.anchor_index_at(0), Some(2));

        // Penetrate image attachment filename
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, "porcelain-contrast.png"));
        assert_eq!(cache.filtered_len(), 1);
        assert_eq!(cache.anchor_index_at(0), Some(3));

        // Penetrate trailing file attachment filename
        assert!(cache.sync(1, &anchors, &raw_indices, &transcript, "scroll-trace.log"));
        assert_eq!(cache.filtered_len(), 1);
        assert_eq!(cache.anchor_index_at(0), Some(4));

        // Repeated query hits O(1) filter cache without scanning entries again!
        let prev_filter_rebuilds = cache.filter_rebuild_count();
        assert!(!cache.sync(1, &anchors, &raw_indices, &transcript, "  SCROLL-TRACE.LOG  "));
        assert_eq!(cache.filter_rebuild_count(), prev_filter_rebuilds);
        assert_eq!(cache.entries_rebuild_count(), 1);
    }

    #[test]
    fn wo185_pin_hysteresis_cancel_escape_and_click_jump_state_machine() {
        let vp = ViewportRect {
            left: 100.0,
            top: 44.0,
            width: 1100.0,
            height: 700.0,
        };
        let mut nav = PromptNavigatorState::default();

        // 1. Hover handle arms open timer; leaving early cancels open timer.
        let open_token_1 = match nav.on_pointer_move(vp, vp.right() - 4.0, vp.top + 350.0, false) {
            PromptNavPointerAction::ArmHoverOpen { token } => token,
            other => panic!("expected ArmHoverOpen, got {other:?}"),
        };
        assert_eq!(
            nav.on_pointer_move(vp, vp.left + 80.0, vp.top + 350.0, false),
            PromptNavPointerAction::CancelHoverOpen
        );
        assert!(!nav.on_hover_open_timer_fired(open_token_1));
        assert!(!nav.is_open());

        // 2. Open panel -> leave hot zone -> arms 180ms close timer -> re-entering BEFORE timer
        //    fires cancels close and stale timer firing is ignored!
        assert!(nav.open_panel());
        let close_token = match nav.on_pointer_move(vp, vp.left + 50.0, vp.top + 200.0, false) {
            PromptNavPointerAction::ArmHoverClose { token } => token,
            other => panic!("expected ArmHoverClose, got {other:?}"),
        };
        assert_eq!(
            nav.on_pointer_move(vp, vp.right() - 2.0, vp.top + 200.0, false),
            PromptNavPointerAction::CancelHoverClose
        );
        assert!(!nav.on_hover_close_timer_fired(close_token, false));
        assert!(nav.is_open());

        // 3. Truly leaving hot zone and letting timer fire collapses unpinned panel.
        let close_token_2 = match nav.on_pointer_move(vp, vp.left + 50.0, vp.top + 200.0, false) {
            PromptNavPointerAction::ArmHoverClose { token } => token,
            other => panic!("expected ArmHoverClose, got {other:?}"),
        };
        assert!(nav.on_hover_close_timer_fired(close_token_2, false));
        assert!(!nav.is_open());

        // 4. Pin mode NEVER auto-collapses on leave, outside click, or item jump.
        nav.open_panel();
        assert!(nav.toggle_pinned());
        assert!(nav.is_pinned());
        assert_eq!(
            nav.on_pointer_move(vp, vp.left + 20.0, vp.top + 200.0, false),
            PromptNavPointerAction::Noop
        );
        assert!(!nav.on_outside_click(false));
        assert!(!nav.on_item_jumped());
        assert!(nav.is_open());
        // Esc while pinned with preview clears preview only, never closing pinned drawer.
        nav.set_preview(0, 0, Some(200.0), 180.0);
        assert_eq!(nav.on_escape(false, false), PromptNavEscapeOutcome::ClearedPreview);
        assert!(nav.is_open());
        assert!(nav.preview_anchor_idx.is_none());

        // 5. Unpin -> Esc with focused non-empty search clears search first; second Esc collapses.
        assert!(!nav.toggle_pinned());
        nav.set_query("GPUI".into());
        assert_eq!(nav.on_escape(true, true), PromptNavEscapeOutcome::ClearSearch);
        assert!(nav.is_open());
        assert!(nav.query.is_empty());
        assert_eq!(nav.on_escape(false, false), PromptNavEscapeOutcome::Collapsed);
        assert!(!nav.is_open());

        // 6. Unpinned click-jump auto-collapses immediately.
        nav.open_panel();
        assert!(nav.on_item_jumped());
        assert!(!nav.is_open());

        // 7. Outside click collapses unpinned panel (unless held open by lightbox).
        nav.open_panel();
        assert!(!nav.on_outside_click(true));
        assert!(nav.is_open());
        assert!(nav.on_outside_click(false));
        assert!(!nav.is_open());
    }

    #[test]
    fn wo185_virtualized_320_turn_list_count_and_default_newest_bottom_scroll() {
        let mut store = WorkbenchStore::empty_state();
        let mut archived_pages = Vec::new();
        // Pages 0..27 (270 older archived turns) + 50 resident turns = 320 turns total.
        for page_idx in 0..27usize {
            let mut page = Vec::with_capacity(20);
            for local in 0..10usize {
                let turn = page_idx * 10 + local + 1;
                page.push(TranscriptItem::user(
                    format!("u-{turn}"),
                    if turn == 42 {
                        "第 42 轮深层归档：排查 GPU Atlas 内存泄漏".to_string()
                    } else {
                        format!("第 #{turn} 轮常规提问")
                    },
                    "09:00",
                ));
                page.push(TranscriptItem::assistant(
                    format!("a-{turn}"),
                    format!("第 #{turn} 轮回复"),
                    "09:01",
                    false,
                ));
            }
            archived_pages.push(page);
        }
        let mut resident = Vec::with_capacity(100);
        for turn in 271..=320usize {
            resident.push(TranscriptItem::user(
                format!("u-{turn}"),
                format!("第 #{turn} 轮最新提问"),
                "10:00",
            ));
            resident.push(TranscriptItem::assistant(
                format!("a-{turn}"),
                format!("第 #{turn} 轮最新回复"),
                "10:01",
                false,
            ));
        }

        let thread = ThreadSummary {
            id: "thr-wo185-320".into(),
            workspace_id: store.active_workspace_id.clone(),
            title: "WO-185 320轮超长会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 100_000,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript: resident,
            archived_history_pages: archived_pages,
            total_transcript_items: 640,
            earliest_loaded_seq: Some(541),
            latest_loaded_seq: Some(640),
            has_older_history: true,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        };
        store.threads.push(thread);
        store.active_thread_id = Some("thr-wo185-320".into());

        let active_thread = store.active_display_thread().unwrap();
        let anchors = store.prompt_anchors_for_thread(active_thread);
        assert_eq!(anchors.len(), 320);

        let raw_indices: Vec<Option<usize>> = anchors
            .iter()
            .map(|a| active_thread.find_transcript_item_index(&a.item_id))
            .collect();

        let mut nav = PromptNavigatorState::default();
        nav.sync_with_anchors(
            &active_thread.id,
            1,
            &anchors,
            &raw_indices,
            &active_thread.transcript,
        );

        // Virtualized list holds all 320 turns and defaults scrolled to bottom newest (#320).
        assert_eq!(nav.list_state.item_count(), 320);
        assert_eq!(nav.list_state.logical_scroll_top().item_ix, 320);
        assert!(!nav.show_scroll_to_bottom);

        // Scrolling far up away from newest reveals the minimal `↓` button; clicking it returns to bottom.
        nav.list_state.scroll_to(gpui::ListOffset {
            item_ix: 12,
            offset_in_item: px(0.),
        });
        assert!(nav.update_scroll_to_bottom_flag());
        assert!(nav.show_scroll_to_bottom);
        nav.scroll_to_bottom();
        assert_eq!(nav.list_state.logical_scroll_top().item_ix, 320);
        assert!(!nav.show_scroll_to_bottom);

        // Stepping up via keyboard focuses the newest prompt (#320, index 319) then #319 (318).
        assert_eq!(nav.step_focus(-1, None), Some((319, 319)));
        assert_eq!(nav.preview_anchor_idx, Some(319));
        assert_eq!(nav.step_focus(-1, None), Some((318, 318)));
        assert_eq!(nav.preview_anchor_idx, Some(318));

        // Searching penetrates unloaded turn #42 across 320 turns cleanly.
        assert!(nav.set_query("GPU Atlas".into()));
        nav.sync_with_anchors(
            &active_thread.id,
            1,
            &anchors,
            &raw_indices,
            &active_thread.transcript,
        );
        assert_eq!(nav.list_state.item_count(), 1);
        assert_eq!(nav.filter_cache.anchor_index_at(0), Some(41));
        assert_eq!(anchors[41].item_id, "u-42");

        // Jumping to unloaded turn #42 triggers `load_earlier_history_until_item` cleanly.
        let prepended = store.load_earlier_history_until_item("thr-wo185-320", "u-42");
        assert!(prepended > 0);
        assert!(
            store
                .active_display_thread()
                .unwrap()
                .find_transcript_item_index("u-42")
                .is_some()
        );

        // Clearing query restores all 320 items anchored back at bottom newest.
        assert!(nav.set_query(String::new()));
        let refreshed_thread = store.active_display_thread().unwrap();
        let refreshed_raw: Vec<Option<usize>> = anchors
            .iter()
            .map(|a| refreshed_thread.find_transcript_item_index(&a.item_id))
            .collect();
        nav.sync_with_anchors(
            &refreshed_thread.id,
            2,
            &anchors,
            &refreshed_raw,
            &refreshed_thread.transcript,
        );
        assert_eq!(nav.list_state.item_count(), 320);
        assert_eq!(nav.list_state.logical_scroll_top().item_ix, 320);
    }

    #[test]
    fn wo185_r1_p1_no_occlude_scroll_guard_and_viewport_leave_inside_expanded_zone() {
        // 1. Source invariants: zero `.occlude()` on drawer/preview card, both keep click + scroll
        //    stop_propagation, and active_turn_num uses O(1) index lookup (zero `.iter().find`).
        let src = include_str!("prompt_rail.rs").replace("\r\n", "\n");
        let prod = src
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("prompt_rail prod source");

        let drawer_start = prod
            .find(".id(\"prompt-nav-drawer\")")
            .expect("prompt-nav-drawer exists");
        let drawer_end = prod[drawer_start..]
            .find(".child(top_bar)")
            .map(|off| drawer_start + off)
            .expect("prompt-nav-drawer children");
        let drawer_src = &prod[drawer_start..drawer_end];
        assert!(
            !drawer_src.contains(".occlude()"),
            "prompt-nav-drawer must NOT use .occlude() (blocks ancestor hover & root on_mouse_move)"
        );
        assert!(drawer_src.contains(".on_mouse_down("));
        assert!(drawer_src.contains(".on_scroll("));
        assert!(drawer_src.contains("cx.stop_propagation()"));

        let pv_start = prod
            .find(".id(\"prompt-nav-preview-card\")")
            .expect("prompt-nav-preview-card exists");
        let pv_end = prod[pv_start..]
            .find(".child(bounds_tracker)")
            .map(|off| pv_start + off)
            .expect("prompt-nav-preview-card children");
        let pv_src = &prod[pv_start..pv_end];
        assert!(
            !pv_src.contains(".occlude()"),
            "prompt-nav-preview-card must NOT use .occlude()"
        );
        assert!(pv_src.contains(".on_mouse_down("));
        assert!(pv_src.contains(".on_scroll("));
        assert!(pv_src.contains("cx.stop_propagation()"));

        let render_fn_start = prod
            .find("pub fn render_prompt_navigator_overlays(")
            .expect("render_prompt_navigator_overlays exists");
        let render_fn_src = &prod[render_fn_start..];
        assert!(
            !render_fn_src.contains("props.anchors.iter().find("),
            "render_prompt_navigator_overlays must resolve active_turn_num in O(1), never linear scan"
        );

        // 2. Runtime guard: on_viewport_leave NEVER arms close while current or last pointer
        //    coordinate lies inside drawer / right-edge / bridge / preview card.
        let vp = ViewportRect {
            left: 220.0,
            top: 44.0,
            width: 1180.0,
            height: 700.0,
        };
        let mut nav = PromptNavigatorState::default();
        nav.open_panel();
        nav.set_preview(0, 0, Some(320.0), 240.0);
        let geom = nav
            .geometry_for_viewport(vp)
            .expect("geometry valid");
        let pv = geom.preview_rect.expect("preview rect present");

        let drawer_pt = (geom.drawer_visual_rect.left + 40.0, geom.drawer_hot_rect.bottom - 6.0);
        let edge_pt = (vp.right(), geom.handle_rect.top + 20.0);
        let preview_pt = (pv.left + 30.0, pv.top + 40.0);

        for pt in [drawer_pt, edge_pt, preview_pt] {
            assert_eq!(
                nav.on_pointer_move(vp, pt.0, pt.1, false),
                PromptNavPointerAction::Noop
            );
            assert_eq!(
                nav.on_viewport_leave(vp, Some(pt), false),
                PromptNavPointerAction::Noop,
                "on_viewport_leave must NOT arm close for in-zone point {pt:?}"
            );
            assert_eq!(
                nav.on_viewport_leave(vp, None, false),
                PromptNavPointerAction::Noop,
                "on_viewport_leave fallback to last_pointer_pos must NOT arm close for {pt:?}"
            );
            assert!(!nav.hover_close_pending);
            assert!(nav.is_open());
        }

        // Genuine exit outside expanded zone cleanly arms 180ms hover-close.
        let outside_pt = (vp.left + 24.0, vp.top + 120.0);
        assert!(matches!(
            nav.on_viewport_leave(vp, Some(outside_pt), false),
            PromptNavPointerAction::ArmHoverClose { .. }
        ));
    }

    #[test]
    fn wo185_r1_p1_completed_footer_unified_viewport_bottom_edge_alignment() {
        // 1. Structural invariant: `thread/mod.rs` places both `list(list_state` and
        //    `prompt_nav_overlays` inside `workbench-thread-transcript-viewport`, strictly
        //    before `completed_label` footer so overlay height == list_state.viewport_bounds().
        let thread_src = include_str!("mod.rs").replace("\r\n", "\n");
        let thread_prod = thread_src
            .split("\n#[cfg(test)]\nmod tests {")
            .next()
            .expect("thread/mod.rs prod source");
        let vp_pos = thread_prod
            .find(".id(\"workbench-thread-transcript-viewport\")")
            .expect("dedicated transcript viewport container must exist");
        let list_pos = thread_prod[vp_pos..]
            .find("list(list_state,")
            .map(|o| vp_pos + o)
            .expect("virtualized list inside viewport container");
        let overlay_pos = thread_prod[vp_pos..]
            .find(".when_some(prompt_nav_overlays,")
            .map(|o| vp_pos + o)
            .expect("prompt_nav_overlays inside viewport container");
        let footer_pos = thread_prod[vp_pos..]
            .find(".when_some(completed_label.clone(),")
            .map(|o| vp_pos + o)
            .expect("completed_label footer after viewport container");
        assert!(
            vp_pos < list_pos && list_pos < overlay_pos && overlay_pos < footer_pos,
            "list and prompt_nav_overlays must share workbench-thread-transcript-viewport strictly before completed_label footer"
        );

        // 2. Geometric invariant with Completed footer (~24px below viewport):
        //    Shell height = 700px (top 44..744), completed footer = 24px (720..744),
        //    so shared viewport (and list_state.viewport_bounds()) is top 44..720 (height = 676).
        let completed_footer_h = 24.0_f32;
        let shell_h = 700.0_f32;
        let vp = ViewportRect {
            left: 220.0,
            top: 44.0,
            width: 1100.0,
            height: shell_h - completed_footer_h,
        };
        let geom = PromptNavigatorGeometry::compute(vp, None, None).expect("valid geometry");
        let rendered_drawer_bottom = vp.bottom() - PROMPT_DRAWER_VERTICAL_INSET;
        assert_eq!(geom.drawer_hot_rect.bottom, rendered_drawer_bottom);

        // Bottom-most row pixel and lower half of the `↓` button (bottom: 12px inside drawer)
        // must ALL remain 100% inside the expanded hot zone (zero 24px bottom dead band).
        let bottom_row_y = rendered_drawer_bottom - 1.0;
        let to_bottom_btn_lower_y = rendered_drawer_bottom - 14.0;
        let drawer_mid_x = (geom.drawer_visual_rect.left + geom.drawer_visual_rect.right) * 0.5;
        let to_bottom_btn_x = geom.drawer_visual_rect.right - 20.0;
        assert!(geom.contains_expanded_point(drawer_mid_x, bottom_row_y));
        assert!(geom.contains_expanded_point(to_bottom_btn_x, to_bottom_btn_lower_y));
        assert!(geom.contains_expanded_point(vp.right(), rendered_drawer_bottom));
    }

    #[test]
    fn wo185_r1_p2_cancel_pending_hover_close_scroll_preserve_and_o1_active_index() {
        // 1. P2-1: cancel_pending_hover_close clears pending flag + invalidates stale token so
        //    after Lightbox/pin interactions, future exits cleanly re-arm and collapse.
        let vp = ViewportRect {
            left: 100.0,
            top: 44.0,
            width: 1100.0,
            height: 700.0,
        };
        let mut nav = PromptNavigatorState::default();
        nav.open_panel();
        let stale_token = match nav.on_pointer_move(vp, vp.left + 40.0, vp.top + 200.0, false) {
            PromptNavPointerAction::ArmHoverClose { token } => token,
            other => panic!("expected ArmHoverClose, got {other:?}"),
        };
        assert!(nav.hover_close_pending);
        assert!(nav.cancel_pending_hover_close());
        assert!(!nav.hover_close_pending);
        assert!(!nav.on_hover_close_timer_fired(stale_token, false));
        assert!(nav.is_open());

        // Subsequent pointer exit outside hot zone MUST re-arm fresh token and collapse cleanly.
        let fresh_token = match nav.on_pointer_move(vp, vp.left + 35.0, vp.top + 200.0, false) {
            PromptNavPointerAction::ArmHoverClose { token } => token,
            other => panic!("expected fresh ArmHoverClose after cancel, got {other:?}"),
        };
        assert_ne!(fresh_token, stale_token);
        assert!(nav.on_hover_close_timer_fired(fresh_token, false));
        assert!(!nav.is_open());

        // 2. P2-2: Appending a new prompt while scrolled up away from bottom MUST preserve
        //    `logical_scroll_top` instead of jumping back to index 0!
        let mut anchors: Vec<ThreadPromptAnchor> = (1..=320usize)
            .map(|n| make_anchor((n * 2 - 1) as i64, &format!("u-{n}"), n))
            .collect();
        let mut transcript: Vec<TranscriptItem> = (1..=320usize)
            .map(|n| TranscriptItem::user(format!("u-{n}"), format!("第 #{n} 轮提问"), "10:00"))
            .collect();
        let mut raw_indices: Vec<Option<usize>> = (0..320).map(Some).collect();

        nav.sync_with_anchors("thr-p2", 1, &anchors, &raw_indices, &transcript);
        assert_eq!(nav.list_state.item_count(), 320);
        nav.list_state.scroll_to(gpui::ListOffset {
            item_ix: 42,
            offset_in_item: px(14.),
        });
        assert!(nav.update_scroll_to_bottom_flag());
        assert!(nav.show_scroll_to_bottom);

        // Append turn #321 -> list grows via splice, scroll stays pinned at item #42 (NOT 0!).
        anchors.push(make_anchor(641, "u-321", 321));
        transcript.push(TranscriptItem::user("u-321", "第 #321 轮新增提问", "10:05"));
        raw_indices.push(Some(320));
        nav.sync_with_anchors("thr-p2", 2, &anchors, &raw_indices, &transcript);
        assert_eq!(nav.list_state.item_count(), 321);
        assert_eq!(nav.list_state.logical_scroll_top().item_ix, 42);
        assert_eq!(nav.list_state.logical_scroll_top().offset_in_item, px(14.));
        assert!(nav.show_scroll_to_bottom);

        // 3. P2-3: O(1)/O(log A) `compute_active_prompt_anchor_index_indexed` matches exact IDs.
        let loaded_positions: Vec<(usize, usize)> = (0..321).map(|i| (i, i)).collect();
        assert_eq!(
            compute_active_prompt_anchor_index_indexed(&anchors, &loaded_positions, true, Some(10), true),
            Some(320)
        );
        assert_eq!(
            compute_active_prompt_anchor_index_indexed(&anchors, &loaded_positions, true, Some(42), false),
            Some(42)
        );
        assert_eq!(anchors[42].turn_index, 43);
    }

    // ========================================================================
    // Retained Cross-WO Regression Tests (`WO-174` / `WO-060` / `WO-028`)
    // ========================================================================

    #[test]
    fn wo174_fallback_summaries_eliminate_empty_placeholder_for_image_annotation_skill_and_file() {
        let pure_img = TranscriptItem::user_with_media(
            "u-img",
            "",
            "10:01",
            Vec::new(),
            Vec::new(),
            vec![sample_image(Some("cargo-build-e0502.png"), "img-1.png")],
        );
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
        let pure_skill_agy = TranscriptItem::user("u-sk-agy", "/grill-me", "10:04");
        let pure_skill_pi = TranscriptItem::user("u-sk-pi", "/skill:workorder", "10:05");
        let pure_skill_codex = TranscriptItem::user("u-sk-codex", "$systematic-debugging", "10:06");
        let pure_files = TranscriptItem::user(
            "u-files",
            "C:\\repo\\transcript_virtual.rs\nC:\\repo\\scroll-anchor-trace.json",
            "10:07",
        );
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
            assert!(!anchor.prompt_preview.trim().is_empty());
            assert!(!anchor.prompt_preview.contains("无文本提问"));
            assert!(!resolve_prompt_anchor_summary(anchor, Some(item)).contains("无文本提问"));
            assert!(!resolve_prompt_anchor_summary(anchor, None).contains("无文本提问"));
        }

        assert!(anchors[0].prompt_preview.contains("cargo-build-e0502.png"));
        assert!(anchors[1].prompt_preview.contains("shell_tint"));
        assert!(anchors[2].prompt_preview.contains("uniform_list"));
        assert_eq!(anchors[3].prompt_preview, "/grill-me");
        assert_eq!(anchors[4].prompt_preview, "/workorder");
        assert_eq!(anchors[5].prompt_preview, "/systematic-debugging");
        assert!(anchors[6].prompt_preview.contains("transcript_virtual.rs"));
        assert!(anchors[7].prompt_preview.contains("WO-173 Skill 玉青胶囊"));
        assert_eq!(anchors[8].prompt_preview, "/cocos-offline-prefab");
        assert!(anchors[9].prompt_preview.contains("侧栏选中态"));
        assert_eq!(anchors[10].prompt_preview, "第 #11 轮提问");

        let legacy_placeholder = ThreadPromptAnchor {
            item_seq: 99,
            item_id: "u-stale".into(),
            turn_index: 7,
            prompt_preview: "（无文本提问）".into(),
            reply_preview: None,
            timestamp: "11:00".into(),
        };
        assert_eq!(
            resolve_prompt_anchor_summary(&legacy_placeholder, None),
            "第 #7 轮提问"
        );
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
    }

    #[test]
    fn wo060_fisheye_wave_width_and_accent_curve_strictly_monotonic() {
        let d0 = compute_wave_tick_metrics(5, Some(5), PromptAnchorTickState::Loaded);
        let d1 = compute_wave_tick_metrics(4, Some(5), PromptAnchorTickState::Loaded);
        let d2 = compute_wave_tick_metrics(3, Some(5), PromptAnchorTickState::Loaded);
        let d3 = compute_wave_tick_metrics(8, Some(5), PromptAnchorTickState::Loaded);
        assert!(d0.width > d1.width && d1.width > d2.width && d2.width > d3.width);
        assert!(d0.accent_mix > d1.accent_mix && d1.accent_mix > d2.accent_mix);
        assert_eq!(d3.accent_mix, 0.0);
    }

    #[test]
    fn wo060_overflow_window_slices_safely_for_large_anchor_counts_and_short_viewports() {
        let mid = compute_compact_rail_layout(100, 600.0, Some(50));
        assert_eq!(mid.visible_range.len(), MAX_VISIBLE_TICKS);
        assert!(mid.visible_range.contains(&50));
        assert!(mid.has_more_above && mid.has_more_below);

        let short = compute_compact_rail_layout(100, 180.0, Some(40));
        assert!(short.visible_range.len() < MAX_VISIBLE_TICKS);
        assert!(short.visible_range.contains(&40));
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
        assert!(is_prompt_anchor_loaded(&anchors[2], &thread));
        assert_eq!(first_loaded_anchor_index(&anchors, &thread), Some(2));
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
    }

    #[test]
    fn wo028_preview_card_top_clamps_within_viewport_bounds() {
        let vh = 560.0;
        let card_h = 184.0;
        let margin = PROMPT_RAIL_PREVIEW_MARGIN;

        assert_eq!(clamp_preview_card_top(20.0, card_h, vh, margin), margin);
        assert_eq!(
            clamp_preview_card_top(540.0, card_h, vh, margin),
            vh - card_h - margin
        );
        assert_eq!(
            clamp_preview_card_top(280.0, card_h, vh, margin),
            280.0 - card_h * 0.5
        );
        assert_eq!(clamp_preview_card_top(60.0, card_h, 120.0, margin), margin);
    }

    #[test]
    fn wo185_wo184_find_bar_coexistence_inset_preview_clearance_and_esc() {
        use crate::thread::find_bar::{
            DEFAULT_FIND_BAR_RIGHT_INSET_PX, FIND_BAR_TOP_INSET_PX, PendingFindJump,
            ThreadFindState, compute_find_bar_right_inset_px, find_bar_bottom_clearance_px,
        };

        // 1) FindBar horizontal right inset linkage:
        //    - Collapsed drawer -> returns 0 reserved -> FindBar sits cleanly at top-right (`32px`
        //      clearing flush 24px hover handle + 8px breathing gap, or `16px` when no anchors).
        //    - Expanded drawer -> reserves `12 + 332 + 12 = 356px`, shifting FindBar left with a
        //      12px gap from `drawer_visual_rect.left` and zero horizontal overlap.
        //    - Very narrow pane (`main_width < 652px`) -> reserves `0.0` so FindBar keeps >= 280px.
        assert_eq!(prompt_nav_find_bar_reserved_right_px(false, 1440.0, 1100.0, 20), 0.0);
        assert_eq!(
            compute_find_bar_right_inset_px(0.0, false, 0.0),
            DEFAULT_FIND_BAR_RIGHT_INSET_PX
        );
        assert_eq!(
            compute_find_bar_right_inset_px(0.0, true, 0.0),
            PROMPT_HANDLE_HOVER_WIDTH + 8.0
        );

        let expanded_reserved = prompt_nav_find_bar_reserved_right_px(true, 1440.0, 1100.0, 20);
        assert_eq!(
            expanded_reserved,
            PROMPT_DRAWER_RIGHT_INSET + PROMPT_DRAWER_WIDTH + PROMPT_PREVIEW_GAP
        );
        assert_eq!(
            compute_find_bar_right_inset_px(expanded_reserved, true, 0.0),
            356.0
        );
        assert_eq!(
            prompt_nav_find_bar_reserved_right_px(true, 1000.0, 560.0, 20),
            0.0,
            "narrow pane must not squish FindBar below 280px"
        );

        // 2) Preview card vertical clearance below open FindBar (with and without status sub-pill)
        //    while preserving zero-dead-seam anti-jitter handle & bridge invariants.
        let mut find_state = ThreadFindState::default();
        assert_eq!(find_bar_bottom_clearance_px(&find_state), 0.0);

        find_state.open_for_thread("thr-coexist", None);
        let clearance_basic = find_bar_bottom_clearance_px(&find_state);
        let basic_find_bottom = FIND_BAR_TOP_INSET_PX + 36.0;
        assert!(
            clearance_basic >= basic_find_bottom + 8.0,
            "basic FindBar clearance ({clearance_basic}) must clear bar bottom ({basic_find_bottom})"
        );

        find_state.pending_jump = Some(PendingFindJump {
            thread_id: "thr-coexist".into(),
            item_id: "u-1".into(),
            item_seq: 1,
            byte_range: 0..4,
        });
        let clearance_sub_pill = find_bar_bottom_clearance_px(&find_state);
        assert!(
            clearance_sub_pill >= basic_find_bottom + 28.0 + 8.0,
            "sub-pill FindBar clearance ({clearance_sub_pill}) must clear status sub-pill too"
        );

        let vp = ViewportRect {
            left: 260.0,
            top: 48.0,
            width: 1100.0,
            height: 760.0,
        };
        let geom_basic = PromptNavigatorGeometry::compute_with_top_clearance(
            vp,
            Some((20.0, 220.0)),
            None,
            clearance_basic,
        )
        .expect("geometry with basic FindBar clearance");
        let pv_basic = geom_basic.preview_rect.expect("preview rect");
        assert!(
            pv_basic.top >= vp.top + clearance_basic,
            "preview card top ({}) must stay strictly below FindBar ({})",
            pv_basic.top,
            vp.top + clearance_basic
        );
        // Right edge of FindBar (`vp.right() - 356`) aligns cleanly with `pv_basic.right` and clears drawer.
        let find_bar_right_x = vp.right() - expanded_reserved;
        assert!(
            find_bar_right_x <= geom_basic.drawer_visual_rect.left - PROMPT_PREVIEW_GAP + 0.01,
            "FindBar right edge ({find_bar_right_x}) must stay >=12px left of drawer ({})",
            geom_basic.drawer_visual_rect.left
        );
        assert!(
            geom_basic.contains_expanded_point(vp.right(), geom_basic.handle_rect.top + 10.0),
            "flush right edge anti-jitter invariant must remain intact with FindBar open"
        );
        assert!(
            geom_basic.contains_expanded_point(
                geom_basic.drawer_visual_rect.left - PROMPT_PREVIEW_GAP * 0.5,
                pv_basic.top + 24.0
            ),
            "drawer-to-preview bridge must stay seamless with FindBar open"
        );

        let geom_sub = PromptNavigatorGeometry::compute_with_top_clearance(
            vp,
            Some((20.0, 220.0)),
            None,
            clearance_sub_pill,
        )
        .expect("geometry with sub-pill FindBar clearance");
        let pv_sub = geom_sub.preview_rect.expect("preview rect with sub-pill");
        assert!(
            pv_sub.top >= vp.top + clearance_sub_pill,
            "preview card top ({}) must shift further down when FindBar sub-pill is visible ({})",
            pv_sub.top,
            vp.top + clearance_sub_pill
        );

        // 3) Esc coexistence state machine: pinned PromptNavigator never swallows/deadlocks FindBar.
        let mut nav = PromptNavigatorState::default();
        nav.open_panel();
        nav.toggle_pinned();
        nav.set_preview(0, 0, Some(180.0), 220.0);
        // First Esc on pinned panel with preview clears preview only.
        assert_eq!(
            nav.on_escape(false, false),
            PromptNavEscapeOutcome::ClearedPreview
        );
        assert!(nav.is_open() && nav.is_pinned());
        // Second Esc on pinned panel without preview returns Unhandled -> falls through to close FindBar!
        assert_eq!(
            nav.on_escape(false, false),
            PromptNavEscapeOutcome::Unhandled
        );
        assert!(nav.is_open() && nav.is_pinned());

        // Unpinned panel: Esc clears focused non-empty search first, then collapses panel,
        // allowing subsequent Esc to close FindBar cleanly.
        nav.toggle_pinned();
        nav.set_query("gpu".into());
        assert_eq!(
            nav.on_escape(true, true),
            PromptNavEscapeOutcome::ClearSearch
        );
        assert!(nav.is_open());
        assert_eq!(nav.on_escape(false, true), PromptNavEscapeOutcome::Collapsed);
        assert!(!nav.is_open());
        assert_eq!(
            nav.on_escape(false, false),
            PromptNavEscapeOutcome::Unhandled
        );
    }
}
