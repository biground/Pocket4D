//! Desktop floating multi-pin AI output capsule with O(1) scroll-viewport awareness,
//! Telegram-style reverse-chronological cycle jumping (`3 -> 2 -> 1 -> 3`), expanded
//! pinned output dropdown list, and automatic `Ctrl+F` / right-prompt-panel avoidance (`WO-190`).
//!
//! Strictly local reading bookmarks — completely independent from "固定事实" (pinned context facts)
//! and never injected into model prompts or context windows.

use gpui::{
    AnyElement, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, WeakEntity, div, prelude::FluentBuilder as _,
    px, svg,
};
use gpui_base::GlobalState;
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::ThreadPinnedOutput;
use workbench_core::store::{format_transcript_timestamp_label, unix_epoch_ms};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::find_bar::FIND_BAR_TOP_INSET_PX;

/// Desktop floating pinned capsule height (DIP), matching `wo190-pinned-output-capsule-preview.html`.
pub const PINNED_CAPSULE_HEIGHT_PX: f32 = 38.0;
/// Top inset (DIP) inside `workbench-thread-transcript-viewport`.
pub const PINNED_CAPSULE_TOP_INSET_PX: f32 = 10.0;
/// Vertical breathing gap (DIP) between capsule bottom and `Ctrl+F` find bar when both are visible.
pub const PINNED_CAPSULE_FIND_BAR_GAP_PX: f32 = 8.0;
/// Maximum capsule width when right prompt navigator panel is collapsed (DIP).
pub const PINNED_CAPSULE_MAX_WIDTH_PX: f32 = 552.0;
/// Maximum capsule width when right prompt navigator panel is expanded (DIP).
pub const PINNED_CAPSULE_MAX_WIDTH_DRAWER_OPEN_PX: f32 = 516.0;
/// Minimum capsule width on narrow panes (DIP).
pub const PINNED_CAPSULE_MIN_WIDTH_PX: f32 = 240.0;
/// Maximum `item_seq` distance loaded continuously via `LoadTranscriptUntilSeq` before switching
/// to a memory-bounded `SelectThreadAtSeq` window jump.
pub const PINNED_JUMP_MAX_CONTINUOUS_LOAD_SPAN: i64 = 200;
/// Duration (ms) of the soft warm amber jump flash highlight on the target AI output.
pub const PINNED_JUMP_HIGHLIGHT_DURATION_MS: u64 = 1450;

/// Deferred jump waiting for an unloaded historical page to arrive from SQLite (`WO-190`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPinnedJump {
    pub thread_id: String,
    pub item_id: String,
    pub item_seq: i64,
}

/// Single-source-of-truth desktop layout geometry for the floating pinned capsule and its
/// coexistence with the `Ctrl+F` find bar and right-side prompt navigator panel (`WO-190`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PinnedCapsuleGeometry {
    /// Capsule left offset (DIP) relative to the transcript viewport.
    pub left_px: f32,
    /// Capsule top offset (DIP) relative to the transcript viewport.
    pub top_px: f32,
    /// Capsule width (DIP).
    pub width_px: f32,
    /// Capsule height (DIP) (`38.0`).
    pub height_px: f32,
    /// Effective top inset (DIP) for the floating `Ctrl+F` find bar so it never overlaps the
    /// capsule vertically (`56.0` when pins > 0).
    pub find_bar_top_inset_px: f32,
}

impl PinnedCapsuleGeometry {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn right_px(self) -> f32 {
        self.left_px + self.width_px
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn bottom_px(self) -> f32 {
        self.top_px + self.height_px
    }
}

/// Computes the effective top inset (DIP) for the floating `Ctrl+F` find bar (`WO-190`).
///
/// - When `has_pinned_outputs` is `true`, yields below the 38px capsule (`10 + 38 + 8 = 56px`)
///   so the capsule and find bar never collide across any viewport width.
/// - When `false`, preserves `FIND_BAR_TOP_INSET_PX` (`8px`).
pub fn compute_find_bar_top_inset_px(has_pinned_outputs: bool) -> f32 {
    if has_pinned_outputs {
        PINNED_CAPSULE_TOP_INSET_PX + PINNED_CAPSULE_HEIGHT_PX + PINNED_CAPSULE_FIND_BAR_GAP_PX
    } else {
        FIND_BAR_TOP_INSET_PX
    }
}

/// Computes the unified vertical top clearance (DIP) for right-side floating overlays (such as
/// `prompt-nav-preview-card`), ensuring zero vertical collision with BOTH the 38px floating
/// pinned output capsule (`56.0` when `has_pinned_outputs` even with `Ctrl+F` closed) and an
/// open `Ctrl+F` find bar (`WO-190`).
pub fn compute_preview_top_clearance_px(
    find_bar_state: &crate::thread::find_bar::ThreadFindState,
    has_pinned_outputs: bool,
) -> f32 {
    let find_top = compute_find_bar_top_inset_px(has_pinned_outputs);
    let find_clearance =
        crate::thread::find_bar::find_bar_bottom_clearance_px_at(find_bar_state, find_top);
    let capsule_clearance = if has_pinned_outputs {
        PINNED_CAPSULE_TOP_INSET_PX + PINNED_CAPSULE_HEIGHT_PX + PINNED_CAPSULE_FIND_BAR_GAP_PX
    } else {
        0.0
    };
    find_clearance.max(capsule_clearance)
}

/// Computes the desktop floating pinned capsule geometry centered over the active reading column,
/// naturally shifting left when the right-side prompt navigator drawer is open and reserving
/// vertical clearance above `Ctrl+F` (`WO-190`).
///
/// Returns `None` when `pinned_count == 0` (0px footprint).
pub fn compute_pinned_capsule_geometry(
    pinned_count: usize,
    main_width: f32,
    content_width: f32,
    prompt_nav_reserved_right_px: f32,
) -> Option<PinnedCapsuleGeometry> {
    if pinned_count == 0 || !main_width.is_finite() || main_width <= 0.0 {
        return None;
    }
    let reserved_right = if prompt_nav_reserved_right_px.is_finite()
        && prompt_nav_reserved_right_px > 0.0
    {
        prompt_nav_reserved_right_px
    } else {
        0.0
    };
    let drawer_open = reserved_right > 0.0;
    let lane_right = (main_width - reserved_right).max(PINNED_CAPSULE_MIN_WIDTH_PX + 24.0);
    let max_cap = if drawer_open {
        PINNED_CAPSULE_MAX_WIDTH_DRAWER_OPEN_PX
    } else {
        PINNED_CAPSULE_MAX_WIDTH_PX
    };
    let side_margin = if drawer_open { 40.0 } else { 92.0 };
    let reading_cap = if content_width.is_finite() && content_width > 0.0 {
        (content_width - 32.0).max(PINNED_CAPSULE_MIN_WIDTH_PX)
    } else {
        max_cap
    };
    let avail_w = (lane_right - side_margin).max(160.0);
    let min_w = PINNED_CAPSULE_MIN_WIDTH_PX.min((lane_right - 24.0).max(120.0));
    let width_px = max_cap.min(reading_cap).min(avail_w).max(min_w);
    let left_px = ((lane_right - width_px) * 0.5).max(12.0);

    Some(PinnedCapsuleGeometry {
        left_px,
        top_px: PINNED_CAPSULE_TOP_INSET_PX,
        width_px,
        height_px: PINNED_CAPSULE_HEIGHT_PX,
        find_bar_top_inset_px: compute_find_bar_top_inset_px(true),
    })
}

/// Pure scroll-viewport-aware active pinned output index resolver (`WO-190`).
///
/// `pinned` MUST be sorted chronologically ascending by `item_seq ASC`
/// (`[#1 oldest, #2 middle, #3 newest]`).
///
/// Rules:
/// - Empty `pinned` -> `None`.
/// - Single pinned item -> `Some(0)` always.
/// - Multiple pinned items:
///   - When `visible_seq_range` is `None` (viewport not yet measured) -> newest (`len - 1`).
///   - Otherwise, picks the nearest pinned output whose `item_seq` is **strictly above** the
///     current viewport (`pin.item_seq < visible_start_seq`).
///     - At the bottom (`#3` above viewport) -> displays `#3`.
///     - Once `#3` enters viewport (`#3.item_seq >= visible_start_seq`) -> automatically switches to `#2`.
///     - Once `#2` enters viewport -> automatically switches to `#1`.
///     - Once `#1` enters viewport (or scrolled above `#1`) -> wraps back to newest `#3`.
pub fn resolve_scroll_aware_pin_index(
    pinned: &[ThreadPinnedOutput],
    visible_seq_range: Option<(i64, i64)>,
) -> Option<usize> {
    if pinned.is_empty() {
        return None;
    }
    if pinned.len() == 1 {
        return Some(0);
    }
    let Some((visible_start_seq, _visible_end_seq)) = visible_seq_range else {
        return Some(pinned.len() - 1);
    };
    // O(log P) binary search over sorted `item_seq ASC`.
    let strictly_above_count = pinned.partition_point(|p| p.item_seq < visible_start_seq);
    if strictly_above_count > 0 {
        Some(strictly_above_count - 1)
    } else {
        Some(pinned.len() - 1)
    }
}

/// Computes the next preview index in the Telegram-style reverse-chronological cycle
/// (`3 -> 2 -> 1 -> 3`) immediately upon clicking a pinned entry at `current_idx` (`WO-190`).
pub fn next_cycle_pin_index(total: usize, current_idx: usize) -> Option<usize> {
    if total == 0 {
        return None;
    }
    if total == 1 {
        return Some(0);
    }
    let cur = current_idx.min(total - 1);
    Some((cur + total - 1) % total)
}

/// Computes the compact left vertical segmented progress indicator `(segment_count, active_segment)`.
/// Shows exact segment count for `1..=5` pins and a proportional 5-segment sliding indicator when `> 5`.
pub fn compute_segment_bar_layout(total: usize, active_idx: usize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let clamped = active_idx.min(total - 1);
    if total <= 5 {
        (total, clamped)
    } else {
        let visual = ((clamped * 4) / (total - 1)).min(4);
        (5, visual)
    }
}

/// Per-shell UI state machine for the floating pinned output capsule (`WO-190`).
#[derive(Debug, Default)]
pub struct PinnedCapsuleState {
    bound_thread_id: Option<String>,
    pub active_index: usize,
    pub list_open: bool,
    pub pending_jump: Option<PendingPinnedJump>,
    last_observed_visible_seq: Option<(i64, i64)>,
    last_pinned_len: usize,
    hold_explicit_index_until_scroll_changes: bool,
}

impl PinnedCapsuleState {
    /// Resets state on thread switch.
    ///
    /// When `next_thread_id` matches the currently bound thread (e.g. `SelectThreadAtSeq` window
    /// reload during an unloaded pinned jump), preserves `active_index`, `pending_jump`, and
    /// explicit hold state while closing the dropdown. Returns `true` if the thread actually changed.
    pub fn reset_for_thread_switch(&mut self, next_thread_id: Option<&str>) -> bool {
        if next_thread_id.is_some() && next_thread_id == self.bound_thread_id.as_deref() {
            self.list_open = false;
            self.last_observed_visible_seq = None;
            return false;
        }
        self.bound_thread_id = next_thread_id.map(str::to_string);
        self.active_index = 0;
        self.list_open = false;
        self.pending_jump = None;
        self.last_observed_visible_seq = None;
        self.last_pinned_len = 0;
        self.hold_explicit_index_until_scroll_changes = false;
        true
    }

    /// Synchronizes `active_index` against the current O(1) visible `item_seq` range.
    ///
    /// Strictly O(log P) (zero transcript scans, zero allocations). Respects in-flight unloaded
    /// jumps (`pending_jump`) and explicit click previews when the viewport hasn't moved yet.
    pub fn sync_with_viewport(
        &mut self,
        thread_id: &str,
        pinned: &[ThreadPinnedOutput],
        visible_seq_range: Option<(i64, i64)>,
    ) {
        if self.bound_thread_id.as_deref() != Some(thread_id) {
            self.bound_thread_id = Some(thread_id.to_string());
            self.list_open = false;
            self.pending_jump = None;
            self.last_observed_visible_seq = None;
            self.last_pinned_len = 0;
            self.hold_explicit_index_until_scroll_changes = false;
        }

        if pinned.is_empty() {
            self.active_index = 0;
            self.list_open = false;
            self.pending_jump = None;
            self.last_pinned_len = 0;
            self.last_observed_visible_seq = visible_seq_range;
            self.hold_explicit_index_until_scroll_changes = false;
            return;
        }

        self.active_index = self.active_index.min(pinned.len() - 1);

        // Keep immediate preview target stable while an async history jump is hydrating.
        if self
            .pending_jump
            .as_ref()
            .is_some_and(|pj| pj.thread_id == thread_id)
        {
            self.last_pinned_len = pinned.len();
            return;
        }

        // When viewport seq range is transiently unavailable (e.g. streaming dirtied display cache),
        // preserve an already-valid `active_index` instead of jumping back to newest `#N`.
        if visible_seq_range.is_none() {
            if self.last_pinned_len == 0 && self.last_observed_visible_seq.is_none() {
                self.active_index = pinned.len() - 1;
            }
            self.last_pinned_len = pinned.len();
            return;
        }

        let viewport_changed = visible_seq_range != self.last_observed_visible_seq;
        let count_changed = pinned.len() != self.last_pinned_len;

        if self.hold_explicit_index_until_scroll_changes {
            if viewport_changed {
                self.hold_explicit_index_until_scroll_changes = false;
                if let Some(next_idx) = resolve_scroll_aware_pin_index(pinned, visible_seq_range) {
                    self.active_index = next_idx;
                }
            }
        } else if viewport_changed || count_changed || self.last_observed_visible_seq.is_none() {
            if let Some(next_idx) = resolve_scroll_aware_pin_index(pinned, visible_seq_range) {
                self.active_index = next_idx;
            }
        }

        self.last_observed_visible_seq = visible_seq_range;
        self.last_pinned_len = pinned.len();
    }

    /// Handles a click on the capsule main body: returns the pinned output to jump to, and
    /// immediately advances the displayed preview to the next entry in the `3 -> 2 -> 1 -> 3` cycle.
    pub fn on_cycle_click(
        &mut self,
        pinned: &[ThreadPinnedOutput],
    ) -> Option<ThreadPinnedOutput> {
        if pinned.is_empty() {
            return None;
        }
        let idx = self.active_index.min(pinned.len() - 1);
        let target = pinned[idx].clone();
        self.active_index = next_cycle_pin_index(pinned.len(), idx).unwrap_or(0);
        self.list_open = false;
        self.hold_explicit_index_until_scroll_changes = true;
        self.last_pinned_len = pinned.len();
        Some(target)
    }

    /// Handles selecting a specific entry from the expanded dropdown list: closes the list,
    /// returns the target entry to jump to, and advances the capsule preview to its next item.
    pub fn on_list_item_pick(
        &mut self,
        pinned: &[ThreadPinnedOutput],
        item_id: &str,
    ) -> Option<ThreadPinnedOutput> {
        let idx = pinned.iter().position(|p| p.item_id == item_id)?;
        let target = pinned[idx].clone();
        self.active_index = next_cycle_pin_index(pinned.len(), idx).unwrap_or(0);
        self.list_open = false;
        self.hold_explicit_index_until_scroll_changes = true;
        self.last_pinned_len = pinned.len();
        Some(target)
    }

    /// Reconciles `active_index` and `list_open` after removing one pinned output.
    pub fn on_item_unpinned(
        &mut self,
        remaining: &[ThreadPinnedOutput],
        removed_index: Option<usize>,
    ) {
        if remaining.is_empty() {
            self.on_cleared();
            return;
        }
        if let Some(rem_ix) = removed_index
            && rem_ix < self.active_index
        {
            self.active_index = self.active_index.saturating_sub(1);
        }
        self.active_index = self.active_index.min(remaining.len() - 1);
        self.last_pinned_len = remaining.len();
    }

    /// Resets state cleanly after clearing all pinned outputs for the active thread.
    pub fn on_cleared(&mut self) {
        self.active_index = 0;
        self.list_open = false;
        self.pending_jump = None;
        self.last_pinned_len = 0;
        self.hold_explicit_index_until_scroll_changes = false;
    }

    /// Returns the currently previewed pinned output (or `None` when empty).
    pub fn active_item<'a>(
        &self,
        pinned: &'a [ThreadPinnedOutput],
    ) -> Option<(usize, &'a ThreadPinnedOutput)> {
        if pinned.is_empty() {
            return None;
        }
        let idx = self.active_index.min(pinned.len() - 1);
        Some((idx, &pinned[idx]))
    }

    /// Returns `"2/3"` when multiple outputs are pinned, or `None` for single/empty pin lists.
    pub fn counter_label(&self, pinned: &[ThreadPinnedOutput]) -> Option<String> {
        if pinned.len() <= 1 {
            return None;
        }
        let idx = self.active_index.min(pinned.len() - 1);
        Some(format!("{}/{}", idx + 1, pinned.len()))
    }
}

pub struct PinnedCapsuleProps<'a> {
    pub thread_id: &'a str,
    pub pinned_outputs: &'a [ThreadPinnedOutput],
    pub state: &'a PinnedCapsuleState,
    pub geometry: PinnedCapsuleGeometry,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Renders the desktop 38px centered frosted floating pinned capsule and its optional expanded
/// "全部置顶清单" dropdown card (`WO-190`). Returns `None` when `pinned_outputs` is empty (0px).
pub fn render_pinned_output_capsule(
    theme: &GpuiTheme,
    props: PinnedCapsuleProps<'_>,
) -> Option<AnyElement> {
    let (active_idx, current_pin) = props.state.active_item(props.pinned_outputs)?;
    let total = props.pinned_outputs.len();
    let list_open = props.state.list_open;
    let is_jumping_history = props
        .state
        .pending_jump
        .as_ref()
        .is_some_and(|pj| pj.thread_id == props.thread_id);
    let (seg_count, active_seg) = compute_segment_bar_layout(total, active_idx);
    let counter_label = props.state.counter_label(props.pinned_outputs);
    let geom = props.geometry;
    let now_ms = unix_epoch_ms();

    let jump_shell = props.shell.clone();
    let list_toggle_shell = props.shell.clone();
    let unpin_current_shell = props.shell.clone();
    let scrim_shell = props.shell.clone();
    let clear_all_shell = props.shell.clone();
    let current_item_id = current_pin.item_id.clone();

    let amber = theme.brand;
    let amber_soft = theme.accent_soft;
    let amber_line = amber.opacity(0.32);
    let amber_line_strong = amber.opacity(0.50);
    let seg_idle = theme.text_ghost.opacity(0.38);
    let capsule_bg = theme.floating.opacity(0.94);
    let capsule_border = if list_open {
        amber_line_strong
    } else {
        theme.line_strong
    };

    let body_tooltip = if total > 1 {
        "点击跳转至该置顶输出，连续点击循环切换"
    } else {
        "点击跳转至该置顶输出"
    };

    let seg_bars = div()
        .w(px(3.))
        .h(px(20.))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .justify_center()
        .gap(px(2.))
        .children((0..seg_count).map(|i| {
            let is_active_seg = i == active_seg;
            div()
                .w(px(2.5))
                .flex_1()
                .min_h(px(3.))
                .rounded_full()
                .bg(if is_active_seg { amber } else { seg_idle })
        }));

    let capsule = div()
        .id("pinned-output-capsule")
        .w_full()
        .h(px(geom.height_px))
        .pl(px(11.))
        .pr(px(5.))
        .rounded(px(11.))
        .bg(capsule_bg)
        .border_1()
        .border_color(capsule_border)
        .shadow(theme.sh_floating.clone())
        .hover(|s| s.bg(theme.floating).border_color(amber_line))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        // Main clickable body: segmented bars + Pin icon + 1-line summary + multi-pin counter
        .child(
            div()
                .id("btn-pinned-capsule-jump")
                .flex_1()
                .min_w(px(0.))
                .h_full()
                .pr(px(6.))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .tooltip(move |window, cx| Tooltip::new(body_tooltip).build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = jump_shell.update(cx, |this, cx| {
                        this.on_click_pinned_capsule_cycle(cx);
                    });
                })
                .child(seg_bars)
                .child(
                    svg()
                        .path(IconName::Pin.path())
                        .size(px(12.))
                        .flex_shrink_0()
                        .text_color(amber.opacity(0.92)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .truncate()
                        .child(if is_jumping_history {
                            format!("正在定位历史输出 · {}", current_pin.preview_text)
                        } else {
                            current_pin.preview_text.clone()
                        }),
                )
                .when_some(counter_label, |row, label| {
                    row.child(
                        div()
                            .id("pinned-capsule-counter")
                            .flex_shrink_0()
                            .px(px(3.))
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_faint)
                            .child(label),
                    )
                }),
        )
        // Right action buttons: expand full pinned list & unpin current
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.))
                .child(
                    div()
                        .id("btn-pinned-capsule-list")
                        .size(px(28.))
                        .rounded(px(7.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(list_open, |el| el.bg(amber_soft))
                        .hover(|s| s.bg(theme.hover))
                        .active(|s| s.bg(theme.active))
                        .tooltip(|window, cx| Tooltip::new("展开全部置顶清单").build(window, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            GlobalState::suppress_text_selection(cx);
                            cx.stop_propagation();
                        })
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = list_toggle_shell.update(cx, |this, cx| {
                                this.toggle_pinned_capsule_list(cx);
                            });
                        })
                        .child(
                            svg()
                                .path(IconName::List.path())
                                .size(px(13.))
                                .text_color(if list_open { amber } else { theme.text_faint }),
                        ),
                )
                .child(
                    div()
                        .id("btn-pinned-capsule-unpin-current")
                        .size(px(28.))
                        .rounded(px(7.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|s| s.bg(theme.bad.opacity(0.12)))
                        .active(|s| s.bg(theme.bad.opacity(0.20)))
                        .tooltip(|window, cx| Tooltip::new("取消当前置顶").build(window, cx))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            GlobalState::suppress_text_selection(cx);
                            cx.stop_propagation();
                        })
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = unpin_current_shell.update(cx, |this, cx| {
                                this.unpin_active_thread_output(current_item_id.clone(), cx);
                            });
                        })
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(13.))
                                .text_color(theme.text_faint),
                        ),
                ),
        );

    let dropdown = list_open.then(|| {
        let rows: Vec<AnyElement> = props
            .pinned_outputs
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let is_active = idx == active_idx;
                let row_jump_shell = props.shell.clone();
                let row_remove_shell = props.shell.clone();
                let jump_id = item.item_id.clone();
                let remove_id = item.item_id.clone();
                let time_label = format_transcript_timestamp_label(item.pinned_at_ms, now_ms);

                div()
                    .id(SharedString::from(format!("pinned-list-item-{}", item.item_id)))
                    .w_full()
                    .px(px(10.))
                    .py(px(9.))
                    .rounded(px(9.))
                    .border_1()
                    .border_color(if is_active {
                        amber_line
                    } else {
                        gpui::transparent_black()
                    })
                    .when(is_active, |el| el.bg(amber_soft))
                    .hover(|s| {
                        if is_active {
                            s.bg(amber_soft)
                        } else {
                            s.bg(theme.hover)
                        }
                    })
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(10.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = row_jump_shell.update(cx, |this, cx| {
                            this.jump_to_pinned_output_from_list(jump_id.clone(), cx);
                        });
                    })
                    // Index number (`01`, `02`, `03`)
                    .child(
                        div()
                            .w(px(22.))
                            .pt(px(1.))
                            .flex_shrink_0()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if is_active { amber } else { theme.text_faint })
                            .child(format!("{:02}", idx + 1)),
                    )
                    // Metadata + 2-line preview summary
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .font(theme.fonts.mono_font.clone())
                                            .font_features(theme.tabular_nums())
                                            .text_size(px(11.5))
                                            .text_color(theme.text_muted)
                                            .child(format!("#{}", item.item_seq)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(theme.text_faint)
                                            .child(time_label),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.))
                                    .overflow_hidden()
                                    .line_clamp(2)
                                    .text_size(px(13.))
                                    .line_height(px(19.))
                                    .text_color(theme.text)
                                    .child(item.preview_text.clone()),
                            ),
                    )
                    // Individual × unpin button
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "btn-pinned-list-unpin-{}",
                                item.item_id
                            )))
                            .size(px(26.))
                            .rounded(px(7.))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(theme.bad.opacity(0.12)))
                            .active(|s| s.bg(theme.bad.opacity(0.20)))
                            .tooltip(|window, cx| Tooltip::new("取消置顶").build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = row_remove_shell.update(cx, |this, cx| {
                                    this.unpin_active_thread_output(remove_id.clone(), cx);
                                });
                            })
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(12.))
                                    .text_color(theme.text_faint),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("pinned-output-dropdown-card")
            .w_full()
            .mt(px(8.))
            .rounded(px(12.))
            .bg(theme.floating)
            .border_1()
            .border_color(theme.line_strong)
            .shadow(theme.sh_overlay.clone())
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_scroll(|_, _, cx| {
                cx.stop_propagation();
            })
            // Header
            .child(
                div()
                    .px(px(13.))
                    .py(px(10.))
                    .border_b_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(7.))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("已置顶输出"),
                    )
                    .child(
                        div()
                            .h(px(18.))
                            .px(px(6.))
                            .rounded_full()
                            .bg(amber_soft)
                            .flex()
                            .items_center()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(amber)
                            .child(total.to_string()),
                    )
                    .child(
                        div()
                            .ml_auto()
                            .text_size(px(11.5))
                            .text_color(theme.text_faint)
                            .child("本地书签 · 不注入上下文"),
                    ),
            )
            // Scrollable pinned items list
            .child(
                div()
                    .id("pinned-output-dropdown-scroll")
                    .max_h(px(292.))
                    .overflow_y_scroll()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .children(rows),
            )
            // Footer with "全部取消置顶"
            .child(
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .border_t_1()
                    .border_color(theme.line)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .child(
                        div()
                            .id("btn-pinned-unpin-all")
                            .h(px(28.))
                            .px(px(10.))
                            .rounded(px(7.))
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(theme.bad.opacity(0.12))
                                    .border_color(theme.bad.opacity(0.24))
                            })
                            .active(|s| s.bg(theme.bad.opacity(0.20)))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                let _ = clear_all_shell.update(cx, |this, cx| {
                                    this.clear_all_pinned_outputs(cx);
                                });
                            })
                            .child(
                                svg()
                                    .path(IconName::X.path())
                                    .size(px(12.))
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme.text_muted)
                                    .child("全部取消置顶"),
                            ),
                    ),
            )
    });

    let anchor = div()
        .id("pinned-output-capsule-anchor")
        .absolute()
        .top(px(geom.top_px))
        .left(px(geom.left_px))
        .w(px(geom.width_px))
        .occlude()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(capsule)
        .when_some(dropdown, |el, card| el.child(card));

    if list_open {
        Some(
            div()
                .id("pinned-output-overlay-root")
                .absolute()
                .inset_0()
                .child(
                    div()
                        .id("pinned-output-dropdown-scrim")
                        .absolute()
                        .inset_0()
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            let _ = scrim_shell.update(cx, |this, cx| {
                                this.close_pinned_capsule_list(cx);
                            });
                        }),
                )
                .child(anchor)
                .into_any_element(),
        )
    } else {
        Some(anchor.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::find_bar::{
        FIND_BAR_TOP_INSET_PX, ThreadFindState, find_bar_bottom_clearance_px_at,
    };

    fn make_pin(item_id: &str, item_seq: i64, preview: &str) -> ThreadPinnedOutput {
        ThreadPinnedOutput {
            thread_id: "thr-wo190".to_string(),
            item_id: item_id.to_string(),
            item_seq,
            preview_text: preview.to_string(),
            pinned_at_ms: 1_766_000_000_000 + item_seq * 1000,
        }
    }

    #[test]
    fn wo190_scroll_viewport_awareness_switches_strictly_above_and_wraps() {
        let pins = vec![
            make_pin("a-14", 14, "零停机迁移架构决策"),
            make_pin("a-112", 112, "PostgreSQL 读写分离连接池参数核定"),
            make_pin("a-216", 216, "增量索引与局部虚拟化渲染管线方案"),
        ];

        // 1) At bottom (`#3` seq=216 is strictly above viewport [218, 225]) -> shows `#3` (index 2).
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((218, 225))), Some(2));
        // 2) Scroll up so `#3` (seq=216) enters viewport [214, 220] -> automatically shows `#2` (index 1).
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((214, 220))), Some(1));
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((216, 222))), Some(1));
        // 3) Between `#2` and `#3` [150, 160] -> still shows `#2` (nearest strictly above).
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((150, 160))), Some(1));
        // 4) Scroll up so `#2` (seq=112) enters viewport [110, 118] -> automatically shows `#1` (index 0).
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((110, 118))), Some(0));
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((112, 118))), Some(0));
        // 5) Scroll up so `#1` (seq=14) enters viewport [10, 18] (or above `#1` [1, 8]) -> wraps to `#3` (index 2).
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((10, 18))), Some(2));
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((14, 20))), Some(2));
        assert_eq!(resolve_scroll_aware_pin_index(&pins, Some((1, 8))), Some(2));

        // Single pin always returns Some(0) regardless of scroll position.
        let single = vec![pins[0].clone()];
        assert_eq!(resolve_scroll_aware_pin_index(&single, Some((1, 5))), Some(0));
        assert_eq!(resolve_scroll_aware_pin_index(&single, Some((14, 20))), Some(0));
        assert_eq!(resolve_scroll_aware_pin_index(&single, Some((100, 120))), Some(0));

        // Empty list returns None.
        assert_eq!(resolve_scroll_aware_pin_index(&[], Some((1, 10))), None);
    }

    #[test]
    fn wo190_click_cycle_3_2_1_3_list_pick_and_clear_zero_hide() {
        let pins = vec![
            make_pin("a-14", 14, "#1 架构决策"),
            make_pin("a-112", 112, "#2 连接池参数"),
            make_pin("a-216", 216, "#3 渲染管线"),
        ];

        let mut state = PinnedCapsuleState::default();
        // Start at bottom (`#3` outside viewport): displays `#3` (`3/3`).
        state.sync_with_viewport("thr-wo190", &pins, Some((218, 225)));
        assert_eq!(state.active_index, 2);
        assert_eq!(state.counter_label(&pins).as_deref(), Some("3/3"));

        // Click 1: jumps to `#3` and immediately previews `#2` (`2/3`); landing on `#3` is self-consistent!
        let jump1 = state.on_cycle_click(&pins).expect("jump #3");
        assert_eq!(jump1.item_id, "a-216");
        assert_eq!(state.active_index, 1);
        assert_eq!(state.counter_label(&pins).as_deref(), Some("2/3"));
        state.sync_with_viewport("thr-wo190", &pins, Some((216, 222)));
        assert_eq!(state.active_index, 1, "landing on #3 must stay on #2 without bouncing");

        // Click 2: jumps to `#2` and immediately previews `#1` (`1/3`); landing on `#2` stays on `#1`.
        let jump2 = state.on_cycle_click(&pins).expect("jump #2");
        assert_eq!(jump2.item_id, "a-112");
        assert_eq!(state.active_index, 0);
        assert_eq!(state.counter_label(&pins).as_deref(), Some("1/3"));
        state.sync_with_viewport("thr-wo190", &pins, Some((112, 118)));
        assert_eq!(state.active_index, 0, "landing on #2 must stay on #1 without bouncing");

        // Click 3: jumps to `#1` and immediately wraps preview to `#3` (`3/3`); landing on `#1` stays on `#3`.
        let jump3 = state.on_cycle_click(&pins).expect("jump #1");
        assert_eq!(jump3.item_id, "a-14");
        assert_eq!(state.active_index, 2);
        assert_eq!(state.counter_label(&pins).as_deref(), Some("3/3"));
        state.sync_with_viewport("thr-wo190", &pins, Some((14, 20)));
        assert_eq!(state.active_index, 2, "landing on #1 must wrap cleanly to #3");

        // Click 4: completes cycle back to `#3` -> previews `#2`.
        let jump4 = state.on_cycle_click(&pins).expect("cycle back to #3");
        assert_eq!(jump4.item_id, "a-216");
        assert_eq!(state.active_index, 1);

        // Pick `#2` directly from expanded dropdown list -> closes list, jumps `#2`, previews `#1`.
        state.list_open = true;
        let list_pick = state
            .on_list_item_pick(&pins, "a-112")
            .expect("list pick #2");
        assert_eq!(list_pick.item_id, "a-112");
        assert!(!state.list_open);
        assert_eq!(state.active_index, 0);
        state.sync_with_viewport("thr-wo190", &pins, Some((112, 118)));
        assert_eq!(state.active_index, 0);

        // Single pin hides counter label.
        let single = vec![pins[0].clone()];
        state.sync_with_viewport("thr-wo190", &single, Some((14, 20)));
        assert_eq!(state.active_index, 0);
        assert_eq!(state.counter_label(&single), None);

        // Clear all -> hides dropdown, active_item is None, geometry returns None (0px footprint).
        state.list_open = true;
        state.on_cleared();
        assert!(!state.list_open);
        assert!(state.active_item(&[]).is_none());
        assert!(compute_pinned_capsule_geometry(0, 1100.0, 724.0, 0.0).is_none());
    }

    #[test]
    fn wo190_find_bar_and_prompt_drawer_avoidance_geometry() {
        // 0 pins -> capsule absent (0px), Ctrl+F uses baseline top inset (8px).
        assert!(compute_pinned_capsule_geometry(0, 1100.0, 724.0, 0.0).is_none());
        assert_eq!(compute_find_bar_top_inset_px(false), FIND_BAR_TOP_INSET_PX);

        // Pins present + right prompt drawer collapsed:
        // Capsule sits at y=[10, 48] centered in main pane; Ctrl+F yields to y=56 (>= 48 + 8).
        let geom = compute_pinned_capsule_geometry(3, 1100.0, 724.0, 0.0)
            .expect("capsule geometry with 3 pins");
        assert_eq!(geom.height_px, PINNED_CAPSULE_HEIGHT_PX);
        assert_eq!(geom.top_px, PINNED_CAPSULE_TOP_INSET_PX);
        assert!(
            geom.find_bar_top_inset_px >= geom.bottom_px() + PINNED_CAPSULE_FIND_BAR_GAP_PX,
            "Ctrl+F top ({}) must strictly clear capsule bottom ({}) + gap",
            geom.find_bar_top_inset_px,
            geom.bottom_px()
        );
        // Centered horizontally in 1100px pane.
        let center_x = geom.left_px + geom.width_px * 0.5;
        assert!((center_x - 550.0).abs() < 0.5);

        // With open FindBar at yielded top inset, FindBar clearance pushes below capsule + find bar.
        let mut find_state = ThreadFindState::default();
        find_state.open_for_thread("thr-wo190", None);
        let clearance = find_bar_bottom_clearance_px_at(&find_state, geom.find_bar_top_inset_px);
        assert!(
            clearance >= geom.find_bar_top_inset_px + 36.0 + 8.0,
            "preview top clearance ({clearance}) must clear shifted Ctrl+F bar"
        );

        // Pins present + right prompt navigator drawer expanded (`reserved_right = 356px`):
        // Capsule shifts left cleanly so `right_px <= main_width - reserved_right` (zero collision).
        let drawer_reserved = 356.0_f32;
        let geom_drawer = compute_pinned_capsule_geometry(3, 1100.0, 724.0, drawer_reserved)
            .expect("capsule geometry with drawer open");
        assert!(
            geom_drawer.right_px() <= 1100.0 - drawer_reserved,
            "capsule right ({}) must stay strictly left of right prompt drawer ({})",
            geom_drawer.right_px(),
            1100.0 - drawer_reserved
        );
        assert!(
            geom_drawer.find_bar_top_inset_px >= geom_drawer.bottom_px() + PINNED_CAPSULE_FIND_BAR_GAP_PX
        );
        // Centered within remaining open lane [0, 1100 - 356 = 744].
        let drawer_center_x = geom_drawer.left_px + geom_drawer.width_px * 0.5;
        assert!((drawer_center_x - (1100.0 - drawer_reserved) * 0.5).abs() < 0.5);

        // Segment bar layout invariants.
        assert_eq!(compute_segment_bar_layout(1, 0), (1, 0));
        assert_eq!(compute_segment_bar_layout(3, 1), (3, 1));
        assert_eq!(compute_segment_bar_layout(8, 0), (5, 0));
        assert_eq!(compute_segment_bar_layout(8, 7), (5, 4));
    }

    #[test]
    fn wo190_r1_preview_card_clears_capsule_with_find_bar_closed_and_transient_none_viewport_stable()
    {
        use crate::thread::prompt_rail::{PromptNavigatorGeometry, ViewportRect};
        use workbench_core::model::WorkbenchStore;

        // 1) P1-2: FindBar CLOSED + has_pinned_outputs == true -> preview top clearance is 56px,
        //    so right prompt navigator preview card top sits >= vp.top + 56px (zero overlap with
        //    pinned capsule [10, 48]).
        let find_closed = ThreadFindState::default();
        assert_eq!(compute_preview_top_clearance_px(&find_closed, false), 0.0);
        let clearance_closed_with_pins = compute_preview_top_clearance_px(&find_closed, true);
        assert_eq!(clearance_closed_with_pins, 56.0);

        let vp = ViewportRect {
            left: 240.0,
            top: 44.0,
            width: 1100.0,
            height: 760.0,
        };
        let geom_capsule = compute_pinned_capsule_geometry(3, vp.width, 724.0, 356.0)
            .expect("capsule geometry with drawer open");
        let nav_geom = PromptNavigatorGeometry::compute_with_top_clearance(
            vp,
            Some((12.0, 220.0)),
            None,
            clearance_closed_with_pins,
        )
        .expect("prompt navigator geometry");
        let preview_rect = nav_geom.preview_rect.expect("preview rect");
        assert!(
            preview_rect.top >= vp.top + 56.0,
            "preview card top ({}) must sit >= vp.top + 56 ({}) even with Ctrl+F closed",
            preview_rect.top,
            vp.top + 56.0
        );
        assert!(
            preview_rect.top >= vp.top + geom_capsule.bottom_px() + PINNED_CAPSULE_FIND_BAR_GAP_PX,
            "preview card top ({}) must strictly clear pinned capsule bottom ({})",
            preview_rect.top,
            vp.top + geom_capsule.bottom_px()
        );

        // FindBar OPEN + has_pinned_outputs == true -> clearance clears both capsule and FindBar.
        let mut find_open = ThreadFindState::default();
        find_open.open_for_thread("thr-wo190", None);
        let clearance_open_with_pins = compute_preview_top_clearance_px(&find_open, true);
        assert!(clearance_open_with_pins >= 56.0 + 36.0 + 8.0);

        // 2) P2-1: Transient `visible_seq_range == None` preserves existing valid `active_index`
        //    (e.g. during streaming cache dirtying) instead of bouncing back to newest `#3`.
        let pins = vec![
            make_pin("a-14", 14, "#1"),
            make_pin("a-112", 112, "#2"),
            make_pin("a-216", 216, "#3"),
        ];
        let mut state = PinnedCapsuleState::default();
        state.sync_with_viewport("thr-wo190", &pins, Some((214, 220)));
        assert_eq!(state.active_index, 1, "#3 in view -> displays #2");
        state.sync_with_viewport("thr-wo190", &pins, None);
        assert_eq!(
            state.active_index, 1,
            "transient None viewport must preserve current active_index without jumping to newest"
        );

        // 3) P2-4: `WorkbenchStore::apply_thread_pinned_outputs_updated` bumps `transcript_revision`
        //    ONLY when pinned output content actually changes.
        let mut store = WorkbenchStore::empty_state();
        let rev0 = store.transcript_revision;
        store.apply_thread_pinned_outputs_updated("thr-wo190".into(), Vec::new());
        assert_eq!(
            store.transcript_revision, rev0,
            "applying empty pins onto already-empty thread must not bump revision"
        );
        store.apply_thread_pinned_outputs_updated("thr-wo190".into(), pins.clone());
        let rev1 = store.transcript_revision;
        assert!(rev1 > rev0, "first non-empty update must bump revision");
        store.apply_thread_pinned_outputs_updated("thr-wo190".into(), pins);
        assert_eq!(
            store.transcript_revision, rev1,
            "identical re-delivery must not bump revision"
        );
    }
}
