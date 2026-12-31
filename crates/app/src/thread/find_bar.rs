//! Compact floating in-thread `Ctrl+F` search bar, O(1)-cached match index penetrating
//! unloaded history (`archived_history_pages` + SQLite `SearchThreadTranscript`), single-message
//! multi-hit cycling, and right-edge inset coexistence (`WO-184`).

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use gpui::{
    AnyElement, App, Entity, Focusable as _, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, StatefulInteractiveElement, Styled, WeakEntity, WeakFocusHandle,
    Window, div, prelude::FluentBuilder as _, px, svg,
};
use gpui_component::input::{Input, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    MAX_IN_THREAD_SEARCH_MATCHES, ThreadTranscriptMatch, WorkbenchStore,
    extract_searchable_transcript_text, find_all_substring_byte_ranges,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::annotations::InThreadSearchHighlights;

/// Top inset (DIP) of the floating find bar inside the transcript viewport.
pub const FIND_BAR_TOP_INSET_PX: f32 = 8.0;
/// Default right inset (DIP) when neither prompt rail nor right prompt navigator panel is shown.
pub const DEFAULT_FIND_BAR_RIGHT_INSET_PX: f32 = 16.0;
/// Debounce interval (ms) when typing non-empty search queries into the find bar.
pub const FIND_BAR_QUERY_DEBOUNCE_MS: u64 = 45;
/// Maximum distance (in `item_seq` delta) loaded continuously via `LoadTranscriptUntilSeq`
/// before switching to a memory-bounded `SelectThreadAtSeq` window jump.
pub const FIND_BAR_MAX_CONTINUOUS_LOAD_SPAN: i64 = 200;

/// One exact occurrence hit inside the active thread (`WO-184`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadFindMatch {
    pub item_id: String,
    pub item_seq: i64,
    pub byte_range: Range<usize>,
    pub is_loaded: bool,
    /// `true` for `TextView`-rendered message bodies (`UserMessage` / `AssistantMessage`);
    /// `false` for compact cards (`ToolCall` / `Interaction` / `SystemNotice`).
    pub is_text_view_body: bool,
}

/// Deferred jump waiting for an unloaded historical page to arrive from SQLite (`WO-184`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFindJump {
    pub thread_id: String,
    pub item_id: String,
    pub item_seq: i64,
    pub byte_range: Range<usize>,
}

/// O(1) cache key guaranteeing zero per-frame full-transcript scans on steady-state renders
/// (`WO-183` / `WO-184`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ThreadFindCacheKey {
    thread_id: String,
    transcript_revision: u64,
    query: String,
    case_sensitive: bool,
    user_only: bool,
    sqlite_hits_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SqliteHitsScope {
    thread_id: String,
    query: String,
    case_sensitive: bool,
    user_only: bool,
}

/// Authoritative in-thread `Ctrl+F` search state machine & O(1)-cached match index (`WO-184`).
#[derive(Debug, Default)]
pub struct ThreadFindState {
    pub open: bool,
    pub query: String,
    pub case_sensitive: bool,
    pub user_only: bool,
    pub active_index: Option<usize>,
    pub pending_jump: Option<PendingFindJump>,
    pub saved_focus: Option<WeakFocusHandle>,
    bound_thread_id: Option<String>,
    cache_key: Option<ThreadFindCacheKey>,
    matches: Vec<ThreadFindMatch>,
    matches_by_item: HashMap<String, Vec<usize>>,
    unloaded_hit_count: usize,
    sqlite_scope: Option<SqliteHitsScope>,
    sqlite_hits: Vec<ThreadFindMatch>,
    sqlite_hits_generation: u64,
    pending_sqlite_request_id: Option<u64>,
    next_request_id: u64,
    rebuild_count: u64,
}

impl ThreadFindState {
    /// Opens the find bar for `thread_id` (recording `saved_focus` only on fresh open so
    /// repeated `Ctrl+F` refocuses keep the original restore handle).
    pub fn open_for_thread(&mut self, thread_id: &str, saved_focus: Option<WeakFocusHandle>) {
        if !self.open {
            self.open = true;
            self.saved_focus = saved_focus;
        }
        if self.bound_thread_id.as_deref() != Some(thread_id) {
            self.clear_results_only();
            self.bound_thread_id = Some(thread_id.to_string());
        }
    }

    /// Closes the find bar and immediately clears all search matches, pending jumps, and highlights.
    pub fn close(&mut self) -> Option<WeakFocusHandle> {
        self.open = false;
        self.query.clear();
        self.bound_thread_id = None;
        self.clear_results_only();
        self.saved_focus.take()
    }

    /// Resets match state when switching to a different thread or empty state (`None`).
    ///
    /// When `next_thread_id` matches the currently bound thread (e.g. reloading a mid-history
    /// window via `SelectThreadAtSeq` during an unloaded jump), preserves `open`, `query`, flags,
    /// `sqlite_hits`, and `pending_jump` while invalidating `cache_key` so `is_loaded` updates on
    /// the newly hydrated transcript.
    ///
    /// Returns `true` if the active thread genuinely changed (caller should clear input / debounce).
    pub fn reset_for_thread_switch(&mut self, next_thread_id: Option<&str>) -> bool {
        if next_thread_id.is_some() && next_thread_id == self.bound_thread_id.as_deref() {
            self.cache_key = None;
            return false;
        }
        let had_state = self.open
            || !self.query.is_empty()
            || !self.matches.is_empty()
            || self.pending_jump.is_some();
        self.open = false;
        self.query.clear();
        self.bound_thread_id = next_thread_id.map(str::to_string);
        self.saved_focus = None;
        self.clear_results_only();
        had_state
    }

    fn clear_results_only(&mut self) {
        self.active_index = None;
        self.pending_jump = None;
        self.cache_key = None;
        self.matches.clear();
        self.matches_by_item.clear();
        self.unloaded_hit_count = 0;
        self.sqlite_scope = None;
        self.sqlite_hits.clear();
        self.pending_sqlite_request_id = None;
    }

    /// Updates `query`. Returns `true` if the query string changed.
    pub fn set_query(&mut self, query: String) -> bool {
        if self.query == query {
            return false;
        }
        self.query = query;
        self.pending_jump = None;
        self.cache_key = None;
        self.sqlite_scope = None;
        self.sqlite_hits.clear();
        self.pending_sqlite_request_id = None;
        if self.query.is_empty() {
            self.matches.clear();
            self.matches_by_item.clear();
            self.active_index = None;
            self.unloaded_hit_count = 0;
        }
        true
    }

    pub fn toggle_case_sensitive(&mut self) {
        self.case_sensitive = !self.case_sensitive;
        self.pending_jump = None;
        self.cache_key = None;
        self.sqlite_scope = None;
        self.sqlite_hits.clear();
        self.pending_sqlite_request_id = None;
    }

    pub fn toggle_user_only(&mut self) {
        self.user_only = !self.user_only;
        self.pending_jump = None;
        self.cache_key = None;
        self.sqlite_scope = None;
        self.sqlite_hits.clear();
        self.pending_sqlite_request_id = None;
    }

    /// Allocates a monotonic SQLite search request token for `(thread_id, query, case_sensitive, user_only)`.
    pub fn begin_sqlite_request(&mut self, thread_id: &str) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        let req_id = self.next_request_id;
        self.pending_sqlite_request_id = Some(req_id);
        self.sqlite_scope = Some(SqliteHitsScope {
            thread_id: thread_id.to_string(),
            query: self.query.clone(),
            case_sensitive: self.case_sensitive,
            user_only: self.user_only,
        });
        req_id
    }

    /// Accepts async SQLite `SearchThreadTranscript` results when they match the active request
    /// and query parameters, bumping `sqlite_hits_generation` so the next `ensure_synced` merges
    /// unloaded historical matches chronologically.
    pub fn apply_sqlite_results(
        &mut self,
        thread_id: &str,
        request_id: u64,
        query: &str,
        case_sensitive: bool,
        user_only: bool,
        raw_matches: Vec<ThreadTranscriptMatch>,
    ) -> bool {
        if !self.open
            || self.pending_sqlite_request_id != Some(request_id)
            || self.query != query
            || self.case_sensitive != case_sensitive
            || self.user_only != user_only
        {
            return false;
        }
        self.pending_sqlite_request_id = None;
        self.sqlite_scope = Some(SqliteHitsScope {
            thread_id: thread_id.to_string(),
            query: query.to_string(),
            case_sensitive,
            user_only,
        });
        self.sqlite_hits = raw_matches
            .into_iter()
            .map(|m| ThreadFindMatch {
                byte_range: m.byte_range(),
                item_id: m.item_id,
                item_seq: m.item_seq,
                is_loaded: false,
                is_text_view_body: m.is_text_view_body,
            })
            .collect();
        self.sqlite_hits_generation = self.sqlite_hits_generation.wrapping_add(1);
        self.cache_key = None;
        true
    }

    /// Synchronizes the cached match index against `store`'s active display thread.
    ///
    /// Strictly O(1) on steady-state frames when `(thread_id, transcript_revision, query,
    /// case_sensitive, user_only, sqlite_hits_generation)` is unchanged (zero transcript scans,
    /// zero allocations). Rebuilds only when the cache key changes.
    ///
    /// Returns `true` if a rebuild occurred or stale matches were cleared.
    pub fn ensure_synced(
        &mut self,
        store: &WorkbenchStore,
        preferred_item_id: Option<&str>,
    ) -> bool {
        if !self.open || self.query.is_empty() {
            let had_any = !self.matches.is_empty()
                || self.active_index.is_some()
                || self.cache_key.is_some();
            if had_any {
                self.matches.clear();
                self.matches_by_item.clear();
                self.active_index = None;
                self.unloaded_hit_count = 0;
                self.cache_key = None;
            }
            return had_any;
        }

        let Some(thread) = store.active_display_thread() else {
            let had_any = !self.matches.is_empty() || self.active_index.is_some();
            self.clear_results_only();
            return had_any;
        };

        let rev = store.transcript_revision;
        if let Some(ref key) = self.cache_key
            && key.thread_id == thread.id
            && key.transcript_revision == rev
            && key.query == self.query
            && key.case_sensitive == self.case_sensitive
            && key.user_only == self.user_only
            && key.sqlite_hits_generation == self.sqlite_hits_generation
        {
            return false;
        }

        let prev_active_identity = self
            .active_match()
            .map(|m| (m.item_id.clone(), m.byte_range.clone()));
        let is_remote = store
            .active_remote_thread
            .as_ref()
            .is_some_and(|r| std::ptr::eq(&r.thread, thread));
        let is_active_local =
            !is_remote && store.active_thread_id.as_deref() == Some(thread.id.as_str());

        let mut next_matches: Vec<ThreadFindMatch> = Vec::new();
        let mut seen_item_ids: HashSet<String> = HashSet::new();
        let has_sqlite_merge = !is_remote
            && !self.sqlite_hits.is_empty()
            && self.sqlite_scope.as_ref().is_some_and(|s| {
                s.thread_id == thread.id
                    && s.query == self.query
                    && s.case_sensitive == self.case_sensitive
                    && s.user_only == self.user_only
            });

        // 1. Scan in-memory unloaded `archived_history_pages` chronologically (oldest page first).
        let archived_count: usize = if is_remote {
            0
        } else {
            thread.archived_history_pages.iter().map(Vec::len).sum()
        };
        let mut next_seq: i64 = thread
            .earliest_loaded_seq
            .map(|earliest| earliest.saturating_sub(archived_count as i64).max(1))
            .unwrap_or(1);

        if !is_remote {
            'archived: for page in &thread.archived_history_pages {
                for item in page {
                    let item_seq = next_seq;
                    next_seq = next_seq.saturating_add(1);
                    if has_sqlite_merge {
                        seen_item_ids.insert(item.id().to_string());
                    }
                    let Some((text, is_text_view_body)) =
                        extract_searchable_transcript_text(item, self.user_only)
                    else {
                        continue;
                    };
                    let ranges =
                        find_all_substring_byte_ranges(text, &self.query, self.case_sensitive);
                    for byte_range in ranges {
                        next_matches.push(ThreadFindMatch {
                            item_id: item.id().to_string(),
                            item_seq,
                            byte_range,
                            is_loaded: false,
                            is_text_view_body,
                        });
                        if next_matches.len() >= MAX_IN_THREAD_SEARCH_MATCHES {
                            break 'archived;
                        }
                    }
                }
            }
        }

        // 2. Scan currently resident `thread.transcript` (authoritative for live/streaming items).
        let remote_seq_by_id: Option<HashMap<&str, i64>> = if is_remote
            && let Some(ref remote) = store.active_remote_thread
        {
            Some(
                remote
                    .items_by_seq
                    .iter()
                    .map(|(seq, entry)| (entry.item.id(), *seq))
                    .collect(),
            )
        } else {
            None
        };

        for item in &thread.transcript {
            let item_seq = if let Some(ref map) = remote_seq_by_id {
                map.get(item.id()).copied().unwrap_or(next_seq)
            } else if is_active_local {
                store
                    .active_thread_item_seqs
                    .get(item.id())
                    .copied()
                    .unwrap_or(next_seq)
            } else {
                next_seq
            };
            next_seq = item_seq.saturating_add(1);
            if has_sqlite_merge {
                seen_item_ids.insert(item.id().to_string());
            }
            if next_matches.len() >= MAX_IN_THREAD_SEARCH_MATCHES {
                continue;
            }
            let Some((text, is_text_view_body)) =
                extract_searchable_transcript_text(item, self.user_only)
            else {
                continue;
            };
            let ranges = find_all_substring_byte_ranges(text, &self.query, self.case_sensitive);
            for byte_range in ranges {
                next_matches.push(ThreadFindMatch {
                    item_id: item.id().to_string(),
                    item_seq,
                    byte_range,
                    is_loaded: true,
                    is_text_view_body,
                });
                if next_matches.len() >= MAX_IN_THREAD_SEARCH_MATCHES {
                    break;
                }
            }
        }

        // 3. Merge unloaded SQLite historical hits (excluding items already loaded in memory).
        if has_sqlite_merge {
            let mut merged_any_sqlite = false;
            for hit in &self.sqlite_hits {
                if seen_item_ids.contains(&hit.item_id) {
                    continue;
                }
                if next_matches.len() >= MAX_IN_THREAD_SEARCH_MATCHES {
                    break;
                }
                next_matches.push(ThreadFindMatch {
                    item_id: hit.item_id.clone(),
                    item_seq: hit.item_seq,
                    byte_range: hit.byte_range.clone(),
                    is_loaded: false,
                    is_text_view_body: hit.is_text_view_body,
                });
                merged_any_sqlite = true;
            }
            if merged_any_sqlite {
                next_matches.sort_by(|a, b| {
                    a.item_seq
                        .cmp(&b.item_seq)
                        .then_with(|| a.byte_range.start.cmp(&b.byte_range.start))
                });
            }
        }

        // 4. Build O(1) lookup index per item_id + cached unloaded count.
        let mut by_item: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unloaded_count = 0usize;
        for (idx, m) in next_matches.iter().enumerate() {
            if !m.is_loaded {
                unloaded_count += 1;
            }
            by_item.entry(m.item_id.clone()).or_default().push(idx);
        }

        // 5. Resolve active match index deterministically without jumping unexpectedly.
        let next_active = if next_matches.is_empty() {
            None
        } else if let Some(ref pj) = self.pending_jump
            && pj.thread_id == thread.id
            && let Some(idx) = next_matches
                .iter()
                .position(|m| m.item_id == pj.item_id && m.byte_range == pj.byte_range)
        {
            Some(idx)
        } else if let Some((ref prev_id, ref prev_range)) = prev_active_identity
            && let Some(idx) = next_matches
                .iter()
                .position(|m| &m.item_id == prev_id && &m.byte_range == prev_range)
        {
            Some(idx)
        } else if let Some(pref_id) = preferred_item_id
            && let Some(pref_raw_ix) = thread.find_transcript_item_index(pref_id)
        {
            let mut best_after: Option<(usize, usize)> = None;
            let mut nearest: Option<(usize, usize)> = None;
            let mut raw_by_id: HashMap<&str, usize> =
                HashMap::with_capacity(thread.transcript.len());
            for (ix, it) in thread.transcript.iter().enumerate() {
                raw_by_id.entry(it.id()).or_insert(ix);
            }
            for (match_ix, m) in next_matches.iter().enumerate() {
                if let Some(&raw_ix) = raw_by_id.get(m.item_id.as_str()) {
                    if raw_ix >= pref_raw_ix
                        && best_after.is_none_or(|(best_raw, _)| raw_ix < best_raw)
                    {
                        best_after = Some((raw_ix, match_ix));
                    }
                    let dist = raw_ix.abs_diff(pref_raw_ix);
                    if nearest.is_none_or(|(best_d, _)| dist < best_d) {
                        nearest = Some((dist, match_ix));
                    }
                }
            }
            best_after
                .or(nearest)
                .map(|(_, idx)| idx)
                .or_else(|| next_matches.iter().position(|m| m.is_loaded))
                .or(Some(0))
        } else {
            next_matches
                .iter()
                .position(|m| m.is_loaded)
                .or(Some(0))
        };

        self.matches = next_matches;
        self.matches_by_item = by_item;
        self.unloaded_hit_count = unloaded_count;
        self.active_index = next_active;
        self.bound_thread_id = Some(thread.id.clone());
        self.cache_key = Some(ThreadFindCacheKey {
            thread_id: thread.id.clone(),
            transcript_revision: rev,
            query: self.query.clone(),
            case_sensitive: self.case_sensitive,
            user_only: self.user_only,
            sqlite_hits_generation: self.sqlite_hits_generation,
        });
        self.rebuild_count = self.rebuild_count.saturating_add(1);
        true
    }

    /// Advances (`delta > 0`) or rewinds (`delta < 0`) the active match with wrap-around across
    /// single-message multi-hits and cross-message hits.
    pub fn step(&mut self, delta: isize) -> Option<&ThreadFindMatch> {
        let len = self.matches.len();
        if len == 0 {
            self.active_index = None;
            return None;
        }
        let next = match self.active_index {
            Some(cur) if cur < len => {
                (cur as isize + delta).rem_euclid(len as isize) as usize
            }
            _ => {
                if delta >= 0 {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.active_index = Some(next);
        self.matches.get(next)
    }

    pub fn active_match(&self) -> Option<&ThreadFindMatch> {
        let idx = self.active_index?;
        self.matches.get(idx)
    }

    pub fn matches(&self) -> &[ThreadFindMatch] {
        self.matches.as_slice()
    }

    pub fn unloaded_hit_count(&self) -> usize {
        self.unloaded_hit_count
    }

    pub fn is_sqlite_searching(&self) -> bool {
        self.pending_sqlite_request_id.is_some()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn rebuild_count(&self) -> u64 {
        self.rebuild_count
    }

    /// Formats the compact progress readout (`"3 / 28"`, `"0 / 0"` when no match, `""` when empty).
    pub fn count_label(&self) -> String {
        if self.query.is_empty() {
            String::new()
        } else if self.matches.is_empty() {
            "0 / 0".to_string()
        } else {
            format!(
                "{} / {}",
                self.active_index.unwrap_or(0) + 1,
                self.matches.len()
            )
        }
    }

    /// Returns an O(1) borrowed highlight view for [`crate::thread::annotations::TranscriptTextViewCache`],
    /// or `None` when closed / empty so all search highlights immediately clear.
    pub fn as_highlights(&self) -> Option<InThreadSearchHighlights<'_>> {
        if !self.open || self.query.is_empty() || self.matches.is_empty() {
            return None;
        }
        Some(InThreadSearchHighlights {
            matches_by_item: &self.matches_by_item,
            all_matches: &self.matches,
            active_index: self.active_index,
        })
    }

    /// Returns the active matched item ID when the active match resides on a non-`TextView` card
    /// (`ToolCall`, `Interaction`, `SystemNotice`) so the transcript list can highlight the card.
    pub fn active_card_target_item_id(&self, thread_id: &str) -> Option<&str> {
        if !self.open || self.bound_thread_id.as_deref() != Some(thread_id) {
            return None;
        }
        self.active_match()
            .filter(|m| !m.is_text_view_body)
            .map(|m| m.item_id.as_str())
    }
}

/// Computes the right-edge horizontal clearance (DIP) for the floating find bar so it avoids
/// overlapping both the collapsed right-edge prompt handle and the expanded right-side
/// prompt navigator panel (`right_nav_reserved_px`, `WO-184` × `WO-185`).
pub fn compute_find_bar_right_inset_px(
    right_nav_reserved_px: f32,
    prompt_rail_visible: bool,
    rail_right_px: f32,
) -> f32 {
    let base = if prompt_rail_visible {
        rail_right_px.max(0.0) + crate::thread::prompt_rail::PROMPT_HANDLE_HOVER_WIDTH + 8.0
    } else {
        DEFAULT_FIND_BAR_RIGHT_INSET_PX
    };
    if right_nav_reserved_px.is_finite() && right_nav_reserved_px > 0.0 {
        base.max(right_nav_reserved_px)
    } else {
        base
    }
}

/// Vertical clearance (DIP from top of transcript viewport) below the floating `Ctrl+F` find bar
/// when positioned at `top_inset_px` so adjacent overlays (e.g. `prompt-nav-preview-card`) never
/// collide with the bar or its status sub-pill (`WO-184` × `WO-185` × `WO-190`).
pub fn find_bar_bottom_clearance_px_at(state: &ThreadFindState, top_inset_px: f32) -> f32 {
    if !state.open {
        return 0.0;
    }
    let effective_top = if top_inset_px.is_finite() {
        top_inset_px.max(FIND_BAR_TOP_INSET_PX)
    } else {
        FIND_BAR_TOP_INSET_PX
    };
    let has_query = !state.query.is_empty();
    let has_sub_pill = state.pending_jump.is_some()
        || (state.is_sqlite_searching() && has_query)
        || state.active_match().is_some_and(|m| !m.is_loaded)
        || (has_query && state.unloaded_hit_count() > 0);
    let bar_bottom = effective_top + 36.0 + if has_sub_pill { 28.0 } else { 0.0 };
    bar_bottom + 10.0
}

/// Vertical clearance (DIP from top of transcript viewport) below the floating `Ctrl+F` find bar
/// at its default `FIND_BAR_TOP_INSET_PX` (`WO-184` × `WO-185`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn find_bar_bottom_clearance_px(state: &ThreadFindState) -> f32 {
    find_bar_bottom_clearance_px_at(state, FIND_BAR_TOP_INSET_PX)
}

pub struct FindBarProps<'a> {
    pub state: &'a ThreadFindState,
    pub input: &'a Entity<InputState>,
    /// Top inset (DIP) inside the transcript viewport (`FIND_BAR_TOP_INSET_PX` by default, or
    /// yielded below the 38px pinned output capsule when pins exist, `WO-190`).
    pub top_inset_px: f32,
    /// Right-edge horizontal inset (DIP) clearing right-side prompt navigation controls.
    pub right_inset_px: f32,
    /// Available horizontal budget (DIP) inside the transcript pane.
    pub available_width_px: f32,
    pub shell: WeakEntity<WorkbenchShell>,
}

/// Renders the compact floating top-right `Ctrl+F` search bar (`WO-184`, Feature A).
pub fn render_thread_find_bar(
    theme: &GpuiTheme,
    props: FindBarProps<'_>,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let state = props.state;
    let total = state.matches().len();
    let has_query = !state.query.is_empty();
    let count_text = state.count_label();
    let is_zero = has_query && total == 0 && !state.is_sqlite_searching();
    let is_busy = state.pending_jump.is_some() || state.is_sqlite_searching();
    let active_unloaded = state.active_match().is_some_and(|m| !m.is_loaded);
    let unloaded_hits = state.unloaded_hit_count();
    let input_focused = props.input.read(cx).focus_handle(cx).is_focused(window);

    let max_bar_w = (props.available_width_px - props.right_inset_px - 16.0).clamp(280.0, 490.0);
    let input_w = (max_bar_w - 286.0).clamp(96.0, 178.0);

    let border_col = if input_focused {
        theme.brand.opacity(0.45)
    } else {
        theme.line_strong
    };
    let toggle_active_bg = theme.accent_soft;
    let toggle_active_border = theme.brand.opacity(0.36);

    let sub_pill = if state.pending_jump.is_some() {
        Some((
            "正在加载历史命中…".to_string(),
            false,
            theme.signal_running,
        ))
    } else if state.is_sqlite_searching() && has_query {
        Some(("正在检索历史…".to_string(), false, theme.signal_running))
    } else if active_unloaded {
        Some((
            format!("未加载历史 · 按 Enter 定位（共 {unloaded_hits} 处）"),
            true,
            theme.brand,
        ))
    } else if has_query && unloaded_hits > 0 {
        Some((format!("含 {unloaded_hits} 处未加载历史"), false, theme.brand))
    } else {
        None
    };

    let nav_disabled = total == 0;
    let prev_shell = props.shell.clone();
    let next_shell = props.shell.clone();
    let close_shell = props.shell.clone();
    let case_shell = props.shell.clone();
    let user_shell = props.shell.clone();
    let jump_shell = props.shell.clone();

    let top_inset = if props.top_inset_px.is_finite() {
        props.top_inset_px.max(FIND_BAR_TOP_INSET_PX)
    } else {
        FIND_BAR_TOP_INSET_PX
    };

    div()
        .id("thread-find-bar-wrap")
        .absolute()
        .top(px(top_inset))
        .right(px(props.right_inset_px.max(8.0)))
        .occlude()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(4.))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(
            div()
                .id("thread-find-bar")
                .h(px(36.))
                .max_w(px(max_bar_w))
                .pl(px(10.))
                .pr(px(6.))
                .rounded(px(10.))
                .bg(theme.floating)
                .border_1()
                .border_color(border_col)
                .shadow(theme.sh_floating.clone())
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                // Search icon
                .child(
                    div()
                        .w(px(16.))
                        .h(px(16.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            svg()
                                .path(IconName::Search.path())
                                .size(px(13.))
                                .text_color(if is_busy {
                                    theme.signal_running
                                } else {
                                    theme.text_faint
                                }),
                        ),
                )
                // Search input
                .child(
                    div().w(px(input_w)).min_w(px(96.)).flex_1().child(
                        Input::new(props.input)
                            .h(px(26.))
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false),
                    ),
                )
                // Progress counter (`3 / 28` or `0 / 0`)
                .when(!count_text.is_empty(), |row| {
                    row.child(
                        div()
                            .id("thread-find-count")
                            .px(px(4.))
                            .min_w(px(40.))
                            .flex_shrink_0()
                            .flex()
                            .justify_end()
                            .font(theme.fonts.mono_font.clone())
                            .text_size(px(11.5))
                            .text_color(if is_zero {
                                theme.signal_error
                            } else {
                                theme.text_muted
                            })
                            .child(count_text),
                    )
                })
                // Divider
                .child(
                    div()
                        .w(px(1.))
                        .h(px(16.))
                        .mx(px(1.))
                        .flex_shrink_0()
                        .bg(theme.line),
                )
                // `Aa` case-sensitive toggle
                .child(
                    div()
                        .id("thread-find-case-toggle")
                        .h(px(24.))
                        .px(px(6.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(if state.case_sensitive {
                            toggle_active_border
                        } else {
                            gpui::transparent_black()
                        })
                        .bg(if state.case_sensitive {
                            toggle_active_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if state.case_sensitive {
                            theme.brand
                        } else {
                            theme.text_faint
                        })
                        .hover(|s| {
                            if state.case_sensitive {
                                s.bg(toggle_active_bg)
                            } else {
                                s.bg(theme.hover).text_color(theme.text)
                            }
                        })
                        .tooltip(|window, cx| Tooltip::new("区分大小写").build(window, cx))
                        .on_click(move |_, window, cx| {
                            if let Some(shell) = case_shell.upgrade() {
                                shell.update(cx, |this, cx| {
                                    this.toggle_find_case_sensitive(window, cx);
                                });
                            }
                        })
                        .child("Aa"),
                )
                // `仅提问` user-only toggle
                .child(
                    div()
                        .id("thread-find-user-only-toggle")
                        .h(px(24.))
                        .px(px(6.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(if state.user_only {
                            toggle_active_border
                        } else {
                            gpui::transparent_black()
                        })
                        .bg(if state.user_only {
                            toggle_active_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.5))
                        .font_weight(if state.user_only {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if state.user_only {
                            theme.brand
                        } else {
                            theme.text_faint
                        })
                        .hover(|s| {
                            if state.user_only {
                                s.bg(toggle_active_bg)
                            } else {
                                s.bg(theme.hover).text_color(theme.text)
                            }
                        })
                        .tooltip(|window, cx| {
                            Tooltip::new("仅搜索我的提问（忽略助手与工具）").build(window, cx)
                        })
                        .on_click(move |_, window, cx| {
                            if let Some(shell) = user_shell.upgrade() {
                                shell.update(cx, |this, cx| {
                                    this.toggle_find_user_only(window, cx);
                                });
                            }
                        })
                        .child("仅提问"),
                )
                // Divider
                .child(
                    div()
                        .w(px(1.))
                        .h(px(16.))
                        .mx(px(1.))
                        .flex_shrink_0()
                        .bg(theme.line),
                )
                // Previous match `↑`
                .child(
                    div()
                        .id("thread-find-prev-btn")
                        .size(px(24.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(!nav_disabled, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        })
                        .when(nav_disabled, |el| el.opacity(0.34))
                        .text_color(theme.text_muted)
                        .tooltip(|window, cx| Tooltip::new("上一个 (Shift+Enter)").build(window, cx))
                        .on_click(move |_, window, cx| {
                            if nav_disabled {
                                return;
                            }
                            if let Some(shell) = prev_shell.upgrade() {
                                shell.update(cx, |this, cx| {
                                    this.step_find_match(-1, window, cx);
                                });
                            }
                        })
                        .child(svg().path(IconName::ChevronUp.path()).size(px(13.))),
                )
                // Next match `↓`
                .child(
                    div()
                        .id("thread-find-next-btn")
                        .size(px(24.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(!nav_disabled, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        })
                        .when(nav_disabled, |el| el.opacity(0.34))
                        .text_color(theme.text_muted)
                        .tooltip(|window, cx| Tooltip::new("下一个 (Enter)").build(window, cx))
                        .on_click(move |_, window, cx| {
                            if nav_disabled {
                                return;
                            }
                            if let Some(shell) = next_shell.upgrade() {
                                shell.update(cx, |this, cx| {
                                    this.step_find_match(1, window, cx);
                                });
                            }
                        })
                        .child(svg().path(IconName::ChevronDown.path()).size(px(13.))),
                )
                // Close `×`
                .child(
                    div()
                        .id("thread-find-close-btn")
                        .size(px(24.))
                        .flex_shrink_0()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.text_muted)
                        .hover(|s| s.bg(theme.hover).text_color(theme.text))
                        .tooltip(|window, cx| Tooltip::new("关闭 (Esc)").build(window, cx))
                        .on_click(move |_, window, cx| {
                            if let Some(shell) = close_shell.upgrade() {
                                shell.update(cx, |this, cx| {
                                    this.close_find_bar(true, window, cx);
                                });
                            }
                        })
                        .child(svg().path(IconName::X.path()).size(px(13.))),
                ),
        )
        // Optional subtle historical status pill below the bar
        .when_some(sub_pill, |wrap, (label, clickable, dot_color)| {
            wrap.child(
                div()
                    .id("thread-find-sub-pill")
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(7.))
                    .bg(theme.floating)
                    .border_1()
                    .border_color(theme.line_strong)
                    .shadow(theme.sh_xs.clone())
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .when(clickable, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.border_color(theme.brand.opacity(0.45)))
                            .on_click(move |_, _, cx| {
                                if let Some(shell) = jump_shell.upgrade() {
                                    shell.update(cx, |this, cx| {
                                        this.jump_to_active_find_match(cx);
                                    });
                                }
                            })
                    })
                    .child(div().size(px(6.)).rounded_full().bg(dot_color))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme.text_muted)
                            .child(label),
                    ),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::model::{
        HarnessKind, ThreadRunState, ThreadSummary, ToolCallRecord, ToolPayload, ToolStatus,
        TranscriptItem, TurnMetrics,
    };
    use workbench_core::theme::ToolCategory;

    fn make_test_thread(
        id: &str,
        workspace_id: &str,
        transcript: Vec<TranscriptItem>,
        archived_history_pages: Vec<Vec<TranscriptItem>>,
    ) -> ThreadSummary {
        let archived_items: usize = archived_history_pages.iter().map(Vec::len).sum();
        let total = archived_items + transcript.len();
        let earliest = if transcript.is_empty() {
            None
        } else {
            Some((archived_items + 1) as i64)
        };
        let latest = if total == 0 { None } else { Some(total as i64) };
        ThreadSummary {
            id: id.to_string(),
            workspace_id: workspace_id.to_string(),
            title: "WO-184 测试会话".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 100_000,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript,
            archived_history_pages,
            total_transcript_items: total,
            earliest_loaded_seq: earliest,
            latest_loaded_seq: latest,
            has_older_history: archived_items > 0,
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

    #[test]
    fn wo184_find_bar_single_message_multi_hit_wrap_around_case_and_user_only() {
        let mut store = WorkbenchStore::empty_state();
        let ws_id = store.active_workspace_id.clone();
        let items = vec![
            TranscriptItem::user("u-1", "GPUI 渲染 GPUI 管线 gpui 校验", "10:00"),
            TranscriptItem::tool_call(ToolCallRecord {
                id: "t-1".into(),
                category: ToolCategory::Exec,
                tool_name: "shell".into(),
                summary: "cargo test gpui_render".into(),
                status: ToolStatus::Succeeded,
                line_count: Some(1),
                duration_ms: Some(10),
                payload: ToolPayload::Text {
                    detail: String::new(),
                },
                expanded: false,
            }),
            TranscriptItem::assistant("a-1", "已修复 GPUI 缓存与 gpui 滚动", "10:01", false),
            TranscriptItem::user("u-wake", "[workbench thread watch] gpui done", "10:02"),
            TranscriptItem::user("u-2", "最后再测一遍 GPUI", "10:03"),
        ];
        store
            .threads
            .push(make_test_thread("thr-wo184-1", &ws_id, items, Vec::new()));
        store.active_thread_id = Some("thr-wo184-1".into());

        let mut find = ThreadFindState::default();
        find.open_for_thread("thr-wo184-1", None);
        assert!(find.set_query("GPUI".into()));
        assert!(find.ensure_synced(&store, None));

        // 1) Case-insensitive + all roles: u-1 (3) + t-1 (1) + a-1 (2) + u-wake (1) + u-2 (1) = 8.
        assert_eq!(find.matches().len(), 8);
        assert_eq!(find.count_label(), "1 / 8");
        assert_eq!(find.matches()[0].item_id, "u-1");
        assert_eq!(find.matches()[1].item_id, "u-1");
        assert_eq!(find.matches()[2].item_id, "u-1");
        assert_eq!(
            &"GPUI 渲染 GPUI 管线 gpui 校验"[find.matches()[0].byte_range.clone()],
            "GPUI"
        );
        assert_eq!(
            &"GPUI 渲染 GPUI 管线 gpui 校验"[find.matches()[1].byte_range.clone()],
            "GPUI"
        );
        assert_eq!(
            &"GPUI 渲染 GPUI 管线 gpui 校验"[find.matches()[2].byte_range.clone()],
            "gpui"
        );
        assert!(!find.matches()[3].is_text_view_body, "ToolCall must be card hit");
        assert_eq!(find.matches()[3].item_id, "t-1");
        assert_eq!(find.matches()[4].item_id, "a-1");
        assert_eq!(find.matches()[5].item_id, "a-1");
        assert_eq!(find.matches()[7].item_id, "u-2");

        // 2) Next/prev stepping across intra-message multi-hits and wrap-around.
        for expected in 1..8usize {
            let hit_id = find.step(1).expect("step next").item_id.clone();
            assert_eq!(find.active_index, Some(expected));
            assert_eq!(find.count_label(), format!("{} / 8", expected + 1));
            assert_eq!(hit_id, find.matches()[expected].item_id);
        }
        // Wrap from last -> first.
        find.step(1);
        assert_eq!(find.active_index, Some(0));
        assert_eq!(find.count_label(), "1 / 8");
        // Wrap from first -> last via Shift+Enter (-1).
        find.step(-1);
        assert_eq!(find.active_index, Some(7));
        assert_eq!(find.count_label(), "8 / 8");

        // 3) Toggle `Aa` (case-sensitive): only uppercase `GPUI` matches (u-1 x2, a-1 x1, u-2 x1 = 4).
        find.toggle_case_sensitive();
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 4);
        assert_eq!(
            find.matches()
                .iter()
                .map(|m| m.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["u-1", "u-1", "a-1", "u-2"]
        );

        // 4) Toggle `仅提问` (user-only): excludes assistant, tool, and watch-wake notices -> u-1 x2 + u-2 x1 = 3.
        find.toggle_user_only();
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 3);
        assert_eq!(
            find.matches()
                .iter()
                .map(|m| m.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["u-1", "u-1", "u-2"]
        );

        // 5) Case-insensitive + `仅提问`: u-1 x3 + u-2 x1 = 4 (still excluding u-wake & assistant/tool).
        find.toggle_case_sensitive();
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 4);

        // 6) Zero-match readout `0 / 0`.
        assert!(find.set_query("不存在的词XYZ".into()));
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 0);
        assert_eq!(find.active_index, None);
        assert_eq!(find.count_label(), "0 / 0");
        assert!(find.step(1).is_none());
    }

    #[test]
    fn wo184_find_bar_unloaded_archived_history_penetration_and_load_jump() {
        let mut store = WorkbenchStore::empty_state();
        let ws_id = store.active_workspace_id.clone();

        let page_oldest = vec![
            TranscriptItem::user("u-old-1", "早期历史里的 哨兵词 第一次出现", "09:00"),
            TranscriptItem::assistant("a-old-1", "早期回复正常内容", "09:01", false),
        ];
        let page_near = vec![
            TranscriptItem::user("u-old-2", "中间历史提问", "09:30"),
            TranscriptItem::assistant("a-old-2", "中间历史回复包含 哨兵词 第二次", "09:31", false),
        ];
        let resident = vec![
            TranscriptItem::user("u-live-1", "当前已加载提问", "10:00"),
            TranscriptItem::assistant("a-live-1", "当前已加载回复包含 哨兵词 第三次", "10:01", false),
        ];

        store.threads.push(make_test_thread(
            "thr-wo184-arch",
            &ws_id,
            resident,
            vec![page_oldest, page_near],
        ));
        store.active_thread_id = Some("thr-wo184-arch".into());

        let mut find = ThreadFindState::default();
        find.open_for_thread("thr-wo184-arch", None);
        find.set_query("哨兵词".into());
        assert!(find.ensure_synced(&store, None));

        // Penetrates both archived pages + resident transcript chronologically.
        assert_eq!(find.matches().len(), 3);
        assert_eq!(find.unloaded_hit_count(), 2);
        assert_eq!(find.matches()[0].item_id, "u-old-1");
        assert!(!find.matches()[0].is_loaded);
        assert_eq!(find.matches()[1].item_id, "a-old-2");
        assert!(!find.matches()[1].is_loaded);
        assert_eq!(find.matches()[2].item_id, "a-live-1");
        assert!(find.matches()[2].is_loaded);
        assert!(find.matches()[0].item_seq < find.matches()[1].item_seq);
        assert!(find.matches()[1].item_seq < find.matches()[2].item_seq);

        // Initial active hit prefers first loaded match (`a-live-1`, index 2).
        assert_eq!(find.active_index, Some(2));

        // Step next wraps to oldest unloaded archived hit (`u-old-1`, index 0).
        let target = find.step(1).expect("wrap to oldest unloaded hit").clone();
        assert_eq!(target.item_id, "u-old-1");
        assert!(!target.is_loaded);

        // Trigger `load_earlier_history_until_item` -> hydrates archived pages and bumps revision.
        let rev_before = store.transcript_revision;
        let prepended = store.load_earlier_history_until_item("thr-wo184-arch", &target.item_id);
        assert_eq!(prepended, 4);
        assert!(store.transcript_revision > rev_before);

        // Re-sync refreshes `is_loaded = true` and stays locked on `u-old-1`.
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.unloaded_hit_count(), 0);
        assert!(find.matches().iter().all(|m| m.is_loaded));
        assert_eq!(
            find.active_match().map(|m| m.item_id.as_str()),
            Some("u-old-1")
        );
        let thread = store.active_display_thread().unwrap();
        assert_eq!(thread.find_transcript_item_index("u-old-1"), Some(0));
    }

    #[test]
    fn wo184_find_bar_steady_state_o1_cache_hit_and_revision_invalidation() {
        let mut store = WorkbenchStore::empty_state();
        let ws_id = store.active_workspace_id.clone();

        let mut transcript = Vec::with_capacity(1050);
        for turn in 0..350usize {
            transcript.push(TranscriptItem::user(
                format!("u-{turn}"),
                format!("第 {turn} 轮排查 GPUI 帧耗"),
                "10:00",
            ));
            transcript.push(TranscriptItem::system_notice(
                format!("n-{turn}"),
                format!("步骤 {turn}"),
                "10:00",
            ));
            transcript.push(TranscriptItem::assistant(
                format!("a-{turn}"),
                format!("第 {turn} 轮回复：GPUI 优化已完成"),
                "10:01",
                false,
            ));
        }
        store.threads.push(make_test_thread(
            "thr-wo184-perf",
            &ws_id,
            transcript,
            Vec::new(),
        ));
        store.active_thread_id = Some("thr-wo184-perf".into());

        let mut find = ThreadFindState::default();
        find.open_for_thread("thr-wo184-perf", None);
        find.set_query("GPUI".into());

        // First sync scans once and caches 700 matches.
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 700);
        assert_eq!(find.rebuild_count(), 1);

        // 50 steady-state render frames MUST hit the O(1) cache key with ZERO rescans.
        for _ in 0..50 {
            assert!(!find.ensure_synced(&store, None));
        }
        assert_eq!(find.rebuild_count(), 1);

        // Mutating transcript & bumping `transcript_revision` invalidates immediately.
        store.threads[0].transcript.push(TranscriptItem::assistant(
            "a-350",
            "新增一条 GPUI 命中消息",
            "10:02",
            false,
        ));
        store.bump_transcript_revision();

        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 701);
        assert_eq!(find.rebuild_count(), 2);

        // Steady-state immediately resumes O(1) cache hits.
        for _ in 0..20 {
            assert!(!find.ensure_synced(&store, None));
        }
        assert_eq!(find.rebuild_count(), 2);
    }

    #[test]
    fn wo184_find_bar_thread_switch_reset_and_right_inset_coexistence() {
        let mut store = WorkbenchStore::empty_state();
        let ws_id = store.active_workspace_id.clone();
        store.threads.push(make_test_thread(
            "thr-a",
            &ws_id,
            vec![TranscriptItem::user("u-a", "测试关键词 alpha", "10:00")],
            Vec::new(),
        ));
        store.active_thread_id = Some("thr-a".into());

        let mut find = ThreadFindState::default();
        find.open_for_thread("thr-a", None);
        find.set_query("alpha".into());
        assert!(find.ensure_synced(&store, None));
        assert_eq!(find.matches().len(), 1);

        // Same-thread reload (e.g. SelectThreadAtSeq) preserves open/query/pending_jump.
        find.pending_jump = Some(PendingFindJump {
            thread_id: "thr-a".into(),
            item_id: "u-a".into(),
            item_seq: 1,
            byte_range: 16..21,
        });
        assert!(!find.reset_for_thread_switch(Some("thr-a")));
        assert!(find.open);
        assert_eq!(find.query, "alpha");
        assert!(find.pending_jump.is_some());

        // Switching to a different thread resets and clears all matches/highlights.
        assert!(find.reset_for_thread_switch(Some("thr-b")));
        assert!(!find.open);
        assert!(find.query.is_empty());
        assert!(find.matches().is_empty());
        assert!(find.as_highlights().is_none());

        // Right-side coexistence inset calculations.
        assert_eq!(
            compute_find_bar_right_inset_px(0.0, false, 10.0),
            DEFAULT_FIND_BAR_RIGHT_INSET_PX
        );
        let with_rail = compute_find_bar_right_inset_px(0.0, true, 10.0);
        assert!(with_rail >= 10.0 + crate::thread::prompt_rail::PROMPT_HANDLE_HOVER_WIDTH + 8.0);
        let with_drawer = compute_find_bar_right_inset_px(356.0, true, 10.0);
        assert_eq!(with_drawer, 356.0);
    }
}

