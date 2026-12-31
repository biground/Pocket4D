//! Active-thread `TextViewState` cache, streaming `push_str` synchronization,
//! cross-block / cross-message selection inspection, persistent `RangeHighlight` syncing,
//! floating "添加批注" button & input popover, and cache eviction on thread switch (`V3-11`).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, WeakEntity, Window, div, point,
    prelude::FluentBuilder as _, px, svg,
};
use gpui_base::{ElementExt as _, GlobalState, TextSelection};
use gpui_component::input::{Input, InputState};
use gpui_component::text::{CaretAffinity, RangeHighlight, TextViewState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    AnchorLinkifiedMarkdown, AnnotationSourceSpan, DraftAnnotation, ThreadSummary, TranscriptItem,
    find_user_message_skill_highlight_ranges, linkify_annotation_anchors_markdown,
};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::math::{self, NormalizedMathMarkdown};
use crate::thread::rich_markdown::{
    self, NormalizedFootnoteMarkdown, NormalizedSingleTildeMarkdown, SharedSingleTildeEscapeMap,
};

use crate::right_panel::files::{GitGroup, git_base, git_patch};

/// Multi-match in-thread `Ctrl+F` highlights passed into [`TranscriptTextViewCache`] (`WO-184`).
///
/// Strictly O(visible): `matches_by_item` provides O(1) lookup per mounted `TextViewState` entry,
/// layering ordinary matches (`kind = 6`, soft amber) strictly beneath the currently active match
/// (`kind = 7`, bright amber).
pub struct InThreadSearchHighlights<'a> {
    pub matches_by_item: &'a HashMap<String, Vec<usize>>,
    pub all_matches: &'a [crate::thread::find_bar::ThreadFindMatch],
    pub active_index: Option<usize>,
}

/// Reachability classification for a draft annotation (`005` / C5):
/// cleanly separates unloaded history pages (`NeedPage`) from genuinely mutated/stale quotes (`Stale`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationReachability {
    Ready,
    NeedPage,
    Loading,
    Stale,
    Unavailable,
}

pub fn classify_annotation_reachability(
    ann: &DraftAnnotation,
    thread: Option<&ThreadSummary>,
    is_stale: bool,
    is_loading_page: bool,
) -> AnnotationReachability {
    if is_stale {
        return AnnotationReachability::Stale;
    }
    if workbench_core::model::parse_file_preview_annotation_target(&ann.target_item_id).is_some()
        || DiffAnchor::decode(ann).is_some()
        || ann.target_item_id == crate::right_panel::BTW_CONCLUSION_TARGET_ID
    {
        return AnnotationReachability::Ready;
    }
    let Some(thread) = thread else {
        return AnnotationReachability::Unavailable;
    };
    if thread
        .transcript
        .iter()
        .any(|it| it.id() == ann.target_item_id)
    {
        AnnotationReachability::Ready
    } else if is_loading_page {
        AnnotationReachability::Loading
    } else if thread.has_more_history() {
        AnnotationReachability::NeedPage
    } else {
        AnnotationReachability::Unavailable
    }
}

/// Versioned target ID travels through the existing SQLite draft and queue codecs.
/// The human-readable quote is also sent to the harness, which does not see target IDs.
const DIFF_TARGET: &str = "workbench-diff-v1|";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffAnchor {
    pub thread: String,
    pub root: String,
    pub path: String,
    pub base: String,
    pub group: GitGroup,
    pub old: bool,
    pub number: u32,
    pub original: String,
    pub stale: bool,
}

impl DiffAnchor {
    pub fn label(&self) -> String {
        format!(
            "{} · {} {} · {} · {}",
            self.path,
            if self.old { "旧" } else { "新" },
            self.number,
            self.group.label(),
            self.base.chars().take(10).collect::<String>()
        )
    }

    pub fn annotation(&self, id: String, note: String) -> DraftAnnotation {
        let escape = |s: &str| s.replace('%', "%25").replace('|', "%7C");
        let target = format!(
            "{DIFF_TARGET}{}|{}|{}|{}|{}|{}|{}|{}",
            escape(&self.thread),
            escape(&self.root),
            escape(&self.path),
            escape(&self.base),
            self.group.label(),
            self.old,
            self.number,
            self.stale
        );
        let label = self.label();
        let quote = format!("{label}\n{}", self.original);
        DraftAnnotation::new(id, target, label.len() + 1..quote.len(), quote, note)
    }

    pub fn decode(a: &DraftAnnotation) -> Option<Self> {
        let mut parts = a.target_item_id.strip_prefix(DIFF_TARGET)?.split('|');
        let unescape = |s: &str| s.replace("%7C", "|").replace("%25", "%");
        let thread = unescape(parts.next()?);
        let root = unescape(parts.next()?);
        let path = unescape(parts.next()?);
        let base = unescape(parts.next()?);
        let kind = parts.next()?;
        let group = GitGroup::ALL.into_iter().find(|g| g.label() == kind)?;
        let old = parts.next()?.parse().ok()?;
        let number = parts.next()?.parse().ok()?;
        let stale = parts.next()?.parse().ok()?;
        if parts.next().is_some() || number == 0 {
            return None;
        }
        let original = a.quote.get(a.primary_range())?.to_owned();
        Some(Self {
            thread,
            root,
            path,
            base,
            group,
            old,
            number,
            original,
            stale,
        })
    }

    /// Resolve against the same side and Git layer, never against an unrelated working copy.
    pub fn current(&self) -> Option<Self> {
        let base = git_base(&self.root).ok()?;
        let patch = git_patch(&self.root, self.group, &self.path).ok()?;
        let line = patch
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .find(|l| (if self.old { l.old_line } else { l.new_line }) == Some(self.number))?;
        Some(Self {
            base,
            original: line.content.clone(),
            stale: false,
            ..self.clone()
        })
    }

    pub fn mark_stale(&mut self, ann: &mut DraftAnnotation) {
        self.stale = true;
        ann.target_item_id = self.annotation(String::new(), String::new()).target_item_id;
    }

    /// Only an explicit rebind may replace the original snapshot and clear a latched stale flag.
    pub fn rebind(&self, ann: &mut DraftAnnotation) {
        let mut next = self.clone();
        next.stale = false;
        *ann = next.annotation(ann.id.clone(), ann.note.clone());
    }
}

/// Cheap owner and snapshot check for the draft and queue trays. Never run Git during paint.
pub(crate) fn blocked_diff_target(ann: &DraftAnnotation, key: Option<&str>) -> bool {
    ann.target_item_id.starts_with(DIFF_TARGET)
        && DiffAnchor::decode(ann).is_none_or(|a| a.stale || key != Some(a.thread.as_str()))
}

/// Submission boundary for drafts and queued messages. Recheck the disk even if the
/// inspector is closed. Unreadable or malformed diff anchors fail closed.
pub fn has_stale_annotations(annotations: &[DraftAnnotation]) -> bool {
    annotations.iter().any(|ann| {
        ann.target_item_id.starts_with(DIFF_TARGET)
            && DiffAnchor::decode(ann).is_none_or(|a| a.stale || a.current().as_ref() != Some(&a))
    })
}

/// One non-identity replacement `(raw_range -> display_range)` recorded while transforming a
/// user message into line-break-preserving Markdown (`WO-013`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DisplayReplacement {
    raw_start: usize,
    raw_end: usize,
    display_start: usize,
    display_end: usize,
}

/// Line-break-preserving Markdown projection for a `TranscriptItem::UserMessage`, retaining exact
/// bidirectional UTF-8 byte-offset mapping between the original `raw` user text and the `display`
/// Markdown passed to `TextViewState` (`WO-013`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserMessageMarkdown {
    pub display: String,
    replacements: Vec<DisplayReplacement>,
}

impl UserMessageMarkdown {
    pub fn unchanged(raw: &str) -> Self {
        Self {
            display: raw.to_string(),
            replacements: Vec::new(),
        }
    }

    /// Maps a UTF-8 byte offset in the original raw user message to the corresponding offset in
    /// `display`. When `prefer_end` is `true` and `raw_offset` lands strictly inside a replaced
    /// line-ending span, returns the end of the replacement so range endpoints stay monotonic.
    fn raw_to_display_offset_inner(&self, raw_offset: usize, prefer_end: bool) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if raw_offset <= rep.raw_start {
                return (last_display_end + (raw_offset - last_raw_end)).min(self.display.len());
            }
            if raw_offset < rep.raw_end {
                let target = if prefer_end {
                    rep.display_end
                } else {
                    rep.display_start
                };
                return target.min(self.display.len());
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_display_end + raw_offset.saturating_sub(last_raw_end)).min(self.display.len())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn raw_to_display_offset(&self, raw_offset: usize) -> usize {
        self.raw_to_display_offset_inner(raw_offset, false)
    }

    fn display_to_raw_offset_inner(
        &self,
        display_offset: usize,
        raw_len: usize,
        prefer_end: bool,
    ) -> usize {
        let mut last_raw_end = 0usize;
        let mut last_display_end = 0usize;
        for rep in &self.replacements {
            if display_offset <= rep.display_start {
                return (last_raw_end + (display_offset - last_display_end)).min(raw_len);
            }
            if display_offset < rep.display_end {
                let target = if prefer_end {
                    rep.raw_end
                } else {
                    rep.raw_start
                };
                return target.min(raw_len);
            }
            last_raw_end = rep.raw_end;
            last_display_end = rep.display_end;
        }
        (last_raw_end + display_offset.saturating_sub(last_display_end)).min(raw_len)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn display_to_raw_offset(&self, display_offset: usize, raw_len: usize) -> usize {
        self.display_to_raw_offset_inner(display_offset, raw_len, false)
    }

    pub fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        let start = self.raw_to_display_offset_inner(raw_range.start, false);
        let end = self.raw_to_display_offset_inner(raw_range.end, true);
        start..end.max(start)
    }

    pub fn display_to_raw_range(&self, display_range: Range<usize>, raw_len: usize) -> Range<usize> {
        let start = self.display_to_raw_offset_inner(display_range.start, raw_len, false);
        let end = self.display_to_raw_offset_inner(display_range.end, raw_len, true);
        start..end.max(start)
    }
}

#[derive(Debug, Clone, Copy)]
struct RawLineSpan {
    content_start: usize,
    content_end: usize,
    eol_start: usize,
    eol_end: usize,
}

fn split_raw_lines(raw: &str) -> Vec<RawLineSpan> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut lines = Vec::new();
    let mut i = 0usize;
    let mut line_start = 0usize;

    while i < len {
        if bytes[i] == b'\r' {
            let eol_end = if i + 1 < len && bytes[i + 1] == b'\n' {
                i + 2
            } else {
                i + 1
            };
            lines.push(RawLineSpan {
                content_start: line_start,
                content_end: i,
                eol_start: i,
                eol_end,
            });
            i = eol_end;
            line_start = i;
        } else if bytes[i] == b'\n' {
            lines.push(RawLineSpan {
                content_start: line_start,
                content_end: i,
                eol_start: i,
                eol_end: i + 1,
            });
            i += 1;
            line_start = i;
        } else {
            i += 1;
        }
    }

    if line_start < len {
        lines.push(RawLineSpan {
            content_start: line_start,
            content_end: len,
            eol_start: len,
            eol_end: len,
        });
    }

    lines
}

fn is_blank_line(line: &str) -> bool {
    line.bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn leading_indent_columns(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols = (cols / 4 + 1) * 4,
            _ => break,
        }
    }
    cols
}

fn strip_up_to_3_spaces(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i] == b' ' && i < 3 {
        i += 1;
    }
    if i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        return None;
    }
    Some(&line[i..])
}

/// Strips leading CommonMark blockquote markers (`>`) and returns `(depth, remainder)`.
fn strip_blockquote_markers(mut line: &str) -> (usize, &str) {
    let mut depth = 0usize;
    loop {
        let Some(rest) = strip_up_to_3_spaces(line) else {
            break;
        };
        let Some(after_gt) = rest.strip_prefix('>') else {
            break;
        };
        depth += 1;
        line = after_gt.strip_prefix(' ').unwrap_or(after_gt);
    }
    (depth, line)
}

fn parse_fence_open(line: &str) -> Option<(u8, usize)> {
    let rest = strip_up_to_3_spaces(line)?;
    let bytes = rest.as_bytes();
    let ch = *bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let count = bytes.iter().take_while(|&&b| b == ch).count();
    if count < 3 {
        return None;
    }
    let info = &rest[count..];
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((ch, count))
}

fn is_fence_close(line: &str, fence_ch: u8, fence_len: usize) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let count = bytes.iter().take_while(|&&b| b == fence_ch).count();
    if count < fence_len {
        return false;
    }
    rest[count..].bytes().all(|b| matches!(b, b' ' | b'\t'))
}

fn is_atx_heading(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return false;
    }
    hashes == bytes.len() || matches!(bytes[hashes], b' ' | b'\t')
}

fn is_thematic_break(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let Some(&ch) = rest.as_bytes().first() else {
        return false;
    };
    if !matches!(ch, b'-' | b'_' | b'*') {
        return false;
    }
    let mut count = 0usize;
    for b in rest.bytes() {
        if b == ch {
            count += 1;
        } else if !matches!(b, b' ' | b'\t') {
            return false;
        }
    }
    count >= 3
}

fn is_setext_underline(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let trimmed = rest.trim_end_matches([' ', '\t']);
    let Some(&first) = trimmed.as_bytes().first() else {
        return false;
    };
    matches!(first, b'=' | b'-') && trimmed.bytes().all(|b| b == first)
}

fn is_list_item_start(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if matches!(first, b'-' | b'+' | b'*') {
        return bytes.len() == 1 || matches!(bytes[1], b' ' | b'\t');
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits)
        && digits < bytes.len()
        && matches!(bytes[digits], b'.' | b')')
    {
        return digits + 1 == bytes.len() || matches!(bytes[digits + 1], b' ' | b'\t');
    }
    false
}

fn is_blockquote_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_some_and(|rest| rest.starts_with('>'))
}

fn is_blank_blockquote_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_some_and(|rest| {
        rest.starts_with('>') && rest.bytes().all(|b| matches!(b, b'>' | b' ' | b'\t'))
    })
}

fn is_table_delimiter_row(line: &str) -> bool {
    let trimmed = line.trim_matches([' ', '\t']);
    if trimmed.is_empty() || !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    trimmed
        .bytes()
        .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

fn is_link_reference_definition(line: &str) -> bool {
    let Some(rest) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let Some(after_open) = rest.strip_prefix('[') else {
        return false;
    };
    let bytes = after_open.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b']' {
            return i > 0 && bytes.get(i + 1) == Some(&b':');
        }
        i += 1;
    }
    false
}

fn is_html_block_line(line: &str) -> bool {
    strip_up_to_3_spaces(line).is_some_and(|rest| rest.starts_with('<'))
}

fn is_non_paragraph_line(line: &str) -> bool {
    is_atx_heading(line)
        || is_thematic_break(line)
        || is_link_reference_definition(line)
        || is_html_block_line(line)
}

fn starts_markdown_block(line: &str) -> bool {
    parse_fence_open(line).is_some()
        || is_atx_heading(line)
        || is_thematic_break(line)
        || is_setext_underline(line)
        || is_list_item_start(line)
        || is_blockquote_line(line)
        || is_link_reference_definition(line)
        || is_html_block_line(line)
        || leading_indent_columns(line) >= 4
}

/// Returns the minimal ASCII spaces needed at the end of `line` to form a CommonMark hard break
/// (`  \n`), reusing any trailing ASCII spaces already present on `line`.
fn hard_break_spaces(line: &str) -> &'static str {
    let trailing_spaces = line.bytes().rev().take_while(|&b| b == b' ').count();
    match trailing_spaces {
        0 => "  ",
        1 => " ",
        _ => "",
    }
}

/// Checks whether a backtick run of exact length `ticks` appears on `lines[idx]` (starting at byte
/// `offset_in_line`) or on any subsequent line within the same paragraph (before a blank line or
/// fenced code block).
fn has_matching_inline_code_close(
    lines: &[RawLineSpan],
    raw: &str,
    start_idx: usize,
    start_offset_in_line: usize,
    ticks: usize,
) -> bool {
    for (rel, line) in lines[start_idx..].iter().enumerate() {
        let text = &raw[line.content_start..line.content_end];
        if rel > 0 && (is_blank_line(text) || parse_fence_open(text).is_some()) {
            return false;
        }
        let bytes = text.as_bytes();
        let mut j = if rel == 0 { start_offset_in_line } else { 0 };
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
                if run == ticks {
                    return true;
                }
                j += run;
            } else {
                j += 1;
            }
        }
    }
    false
}

fn update_inline_code_ticks(
    lines: &[RawLineSpan],
    raw: &str,
    idx: usize,
    open_ticks: &mut Option<usize>,
) {
    let text = &raw[lines[idx].content_start..lines[idx].content_end];
    let bytes = text.as_bytes();
    let mut j = 0usize;
    while j < bytes.len() {
        if bytes[j] == b'`' {
            let run = bytes[j..].iter().take_while(|&&b| b == b'`').count();
            j += run;
            match *open_ticks {
                Some(expected) if run == expected => {
                    *open_ticks = None;
                }
                None if has_matching_inline_code_close(lines, raw, idx, j, run) => {
                    *open_ticks = Some(run);
                }
                _ => {}
            }
        } else {
            j += 1;
        }
    }
}

fn emit_replacement(
    display: &mut String,
    replacements: &mut Vec<DisplayReplacement>,
    raw: &str,
    raw_start: usize,
    raw_end: usize,
    replacement: &str,
) {
    let display_start = display.len();
    display.push_str(replacement);
    let display_end = display.len();
    if &raw[raw_start..raw_end] != replacement {
        replacements.push(DisplayReplacement {
            raw_start,
            raw_end,
            display_start,
            display_end,
        });
    }
}

/// Formats a user message for `TextViewState::markdown` so single `\n` line breaks, empty lines,
/// and CRLF endings render faithfully as typed while keeping fenced/indented code blocks, lists,
/// tables, links, inline code, and plain-text copy clean (`WO-013`).
pub fn format_user_message_markdown(raw: &str) -> UserMessageMarkdown {
    if raw.is_empty() || !raw.bytes().any(|b| matches!(b, b'\n' | b'\r')) {
        return UserMessageMarkdown::unchanged(raw);
    }

    let lines = split_raw_lines(raw);
    if lines.is_empty() {
        return UserMessageMarkdown::unchanged(raw);
    }

    let mut display = String::with_capacity(raw.len() + lines.len() * 3);
    let mut replacements = Vec::new();
    // Active fenced code block: `(blockquote_depth, fence_byte, fence_len)`.
    let mut active_fence: Option<(usize, u8, usize)> = None;
    let mut in_indented_code = false;
    let mut in_table = false;
    let mut in_list_context = false;
    let mut can_start_indented_code = true;
    let mut inline_code_ticks: Option<usize> = None;

    let is_table_header_at = |line_ix: usize| -> bool {
        let cur = &raw[lines[line_ix].content_start..lines[line_ix].content_end];
        cur.contains('|')
            && line_ix + 1 < lines.len()
            && is_table_delimiter_row(
                &raw[lines[line_ix + 1].content_start..lines[line_ix + 1].content_end],
            )
    };

    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let text = &raw[line.content_start..line.content_end];
        let has_eol = line.eol_start < line.eol_end;

        // 1. Inside an active fenced code block (top-level or inside a blockquote): preserve exact
        //    code lines and only normalize CRLF/CR to LF.
        if let Some((fence_bq_depth, fch, flen)) = active_fence {
            let (cur_bq_depth, inner) = strip_blockquote_markers(text);
            if fence_bq_depth > 0 && cur_bq_depth < fence_bq_depth {
                // Blockquote ended; close the blockquoted fence and reprocess this line normally.
                active_fence = None;
                can_start_indented_code = true;
                continue;
            }
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            if is_fence_close(inner, fch, flen) {
                active_fence = None;
                can_start_indented_code = true;
            }
            idx += 1;
            continue;
        }

        // 2. Standalone blank line (e.g., leading blank line, blank line inside indented code,
        //    or blank line(s) immediately following a closing code fence).
        if is_blank_line(text) {
            if !in_indented_code && idx > 0 {
                let mut next_non_blank = idx + 1;
                while next_non_blank < lines.len()
                    && is_blank_line(
                        &raw[lines[next_non_blank].content_start..lines[next_non_blank].content_end],
                    )
                {
                    next_non_blank += 1;
                }
                let blank_count = next_non_blank - idx;
                if blank_count >= 2 && next_non_blank < lines.len() {
                    let next_text = &raw
                        [lines[next_non_blank].content_start..lines[next_non_blank].content_end];
                    if !starts_markdown_block(next_text) && !is_table_header_at(next_non_blank) {
                        let sep_start = line.content_start;
                        let sep_end = lines[next_non_blank - 1].eol_end;
                        let extra = blank_count - 1;
                        let mut rep = String::with_capacity(1 + extra * 4);
                        rep.push('\n');
                        for _ in 0..extra {
                            rep.push_str("<br>");
                        }
                        emit_replacement(
                            &mut display,
                            &mut replacements,
                            raw,
                            sep_start,
                            sep_end,
                            &rep,
                        );
                        inline_code_ticks = None;
                        in_table = false;
                        in_list_context = false;
                        can_start_indented_code = true;
                        idx = next_non_blank;
                        continue;
                    }
                }
            }
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            inline_code_ticks = None;
            in_table = false;
            if !in_indented_code {
                in_list_context = false;
                can_start_indented_code = true;
            }
            idx += 1;
            continue;
        }

        // 3. Indented code block continuation / start (4+ leading columns after blank/block).
        if leading_indent_columns(text) >= 4 && (in_indented_code || can_start_indented_code) {
            in_indented_code = true;
            in_table = false;
            in_list_context = false;
            inline_code_ticks = None;
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            idx += 1;
            continue;
        }
        in_indented_code = false;

        // 4. Opening a fenced code block (top-level or inside a blockquote).
        let (bq_depth, bq_inner) = strip_blockquote_markers(text);
        if let Some((fch, flen)) = parse_fence_open(bq_inner) {
            active_fence = Some((bq_depth, fch, flen));
            in_table = false;
            in_list_context = false;
            inline_code_ticks = None;
            can_start_indented_code = false;
            display.push_str(text);
            if has_eol {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
            idx += 1;
            continue;
        }

        // 5. Track GFM tables and list context.
        if !in_table && is_table_header_at(idx) {
            in_table = true;
            in_list_context = false;
            inline_code_ticks = None;
        } else if in_table && !text.contains('|') {
            in_table = false;
        }

        let line_is_list_start = !in_table && is_list_item_start(text);
        if line_is_list_start {
            in_list_context = true;
        }
        let line_is_blockquote = !in_table && is_blockquote_line(text);
        let line_is_non_paragraph = in_table || is_non_paragraph_line(text);
        let line_is_plain_paragraph = !line_is_non_paragraph
            && !line_is_blockquote
            && !in_list_context
            && !is_setext_underline(text);

        if !in_table && !line_is_non_paragraph {
            update_inline_code_ticks(&lines, raw, idx, &mut inline_code_ticks);
        } else {
            inline_code_ticks = None;
        }

        // Emit this non-blank line's content verbatim.
        display.push_str(text);

        // Look ahead to see if one or more blank lines immediately follow `lines[idx]`.
        let mut next_non_blank = idx + 1;
        while next_non_blank < lines.len()
            && is_blank_line(&raw[lines[next_non_blank].content_start..lines[next_non_blank].content_end])
        {
            next_non_blank += 1;
        }
        let blank_count = next_non_blank - (idx + 1);

        if blank_count > 0 {
            let sep_start = line.eol_start;
            let sep_end = lines[next_non_blank - 1].eol_end;
            inline_code_ticks = None;
            in_table = false;

            if next_non_blank == lines.len() {
                // Trailing blank lines at EOF: normalize each line ending to `\n`.
                let mut normalized = String::with_capacity(blank_count + 1);
                for span in &lines[idx..next_non_blank] {
                    if span.eol_start < span.eol_end {
                        normalized.push('\n');
                    }
                }
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &normalized);
                idx = next_non_blank;
                continue;
            }

            let next_text = &raw[lines[next_non_blank].content_start..lines[next_non_blank].content_end];
            let next_is_plain_paragraph =
                !starts_markdown_block(next_text) && !is_table_header_at(next_non_blank);

            if line_is_plain_paragraph && next_is_plain_paragraph {
                // Keep both paragraphs inside one Markdown paragraph with exact hard break +
                // inline `<br>` nodes so visual blank lines and plain-text copy match the raw
                // newline count 1:1 without introducing spaces or `&nbsp;`.
                let spaces = hard_break_spaces(text);
                let mut rep = String::with_capacity(spaces.len() + 1 + blank_count * 5);
                rep.push_str(spaces);
                rep.push('\n');
                for _ in 0..blank_count {
                    rep.push_str("<br>\n");
                }
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &rep);
                in_list_context = false;
                can_start_indented_code = false;
            } else if blank_count == 1 {
                // Preserve clean standard Markdown block separation around headings, lists,
                // code fences, blockquotes, tables, and rules.
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, "\n\n");
                in_list_context = false;
                can_start_indented_code = true;
            } else if next_is_plain_paragraph {
                // Extra blank lines after a non-paragraph block (e.g. closing code fence) before
                // a plain paragraph: keep `\n\n` plus `(blank_count - 1)` inline `<br>` tags
                // prefixed directly onto the next paragraph line (so CommonMark parses them
                // inline rather than as a zero-height standalone HTML block).
                let extra = blank_count - 1;
                let mut rep = String::with_capacity(2 + extra * 4);
                rep.push_str("\n\n");
                for _ in 0..extra {
                    rep.push_str("<br>");
                }
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &rep);
                in_list_context = false;
                can_start_indented_code = true;
            } else if line_is_plain_paragraph && !text.ends_with('\\') {
                // Extra blank lines after a plain paragraph before a Markdown block (e.g. code
                // fence): attach `(blank_count - 1)` inline `<br>` tags to the preceding paragraph
                // before `\n\n`.
                let extra = blank_count - 1;
                let mut rep = String::with_capacity(extra * 4 + 2);
                for _ in 0..extra {
                    rep.push_str("<br>");
                }
                rep.push_str("\n\n");
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &rep);
                in_list_context = false;
                can_start_indented_code = true;
            } else {
                // Both sides are block constructs (e.g. two code fences): preserve normalized LF
                // count without mutating block syntax.
                let normalized = "\n".repeat(blank_count + 1);
                emit_replacement(&mut display, &mut replacements, raw, sep_start, sep_end, &normalized);
                in_list_context = false;
                can_start_indented_code = true;
            }

            idx = next_non_blank;
            continue;
        }

        // No blank line follows: check whether a single line break to the next non-blank line
        // should become a CommonMark hard break (`  \n`).
        if has_eol && idx + 1 < lines.len() {
            let next_text = &raw[lines[idx + 1].content_start..lines[idx + 1].content_end];
            let (_, next_bq_inner) = strip_blockquote_markers(next_text);
            let next_opens_fence = parse_fence_open(next_bq_inner).is_some();
            let next_is_blockquote = is_blockquote_line(next_text);
            let should_hard_break = inline_code_ticks.is_none()
                && !in_table
                && !line_is_non_paragraph
                && !is_blank_blockquote_line(text)
                && !next_opens_fence
                && !is_atx_heading(next_text)
                && !is_thematic_break(next_text)
                && !is_setext_underline(next_text)
                && !is_list_item_start(next_text)
                && !is_link_reference_definition(next_text)
                && !is_html_block_line(next_text)
                && !is_blank_blockquote_line(next_text)
                && !is_table_header_at(idx + 1)
                && (line_is_blockquote || !next_is_blockquote);

            if should_hard_break {
                let rep = match hard_break_spaces(text) {
                    "" => "\n",
                    " " => " \n",
                    _ => "  \n",
                };
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, rep);
            } else {
                emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
            }
        } else if has_eol {
            emit_replacement(&mut display, &mut replacements, raw, line.eol_start, line.eol_end, "\n");
        }

        can_start_indented_code = line_is_non_paragraph;
        idx += 1;
    }

    UserMessageMarkdown {
        display,
        replacements,
    }
}

/// Matches `gpui_base::text::state::MAX_SYNC_FULL_REPLACE_BYTES` (4 KiB): full replacements at or
/// below this size parse synchronously in `TextViewState::set_text`, whereas larger ones parse
/// asynchronously on the background parser thread.
const TEXT_VIEW_SYNC_REPLACE_LIMIT: usize = 4 * 1024;

/// Fast check for whether `text` already contains a GFM table header + delimiter pair
/// (e.g. `| A | B |\n| --- | --- |` or `A | B\n--- | ---`, including inside blockquotes).
///
/// Used on streaming newline deltas so GFM tables reparse cleanly without sacrificing the
/// zero-rebuild `push_str` path for ordinary prose, lists, or code containing `|`.
fn contains_gfm_table(text: &str) -> bool {
    if !text.contains('|') || !text.contains('-') || !text.contains('\n') {
        return false;
    }
    let mut prev_has_pipe = false;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let (_, inner) = strip_blockquote_markers(line);
        if prev_has_pipe && is_table_delimiter_row(inner) {
            return true;
        }
        prev_has_pipe = inner.contains('|');
    }
    false
}

/// Returns `true` when a streaming append should force a full `TextViewState` reparse instead of
/// `TextViewState::push_str` (`WO-015`).
///
/// Only triggers when the incoming `delta` contains a line break and the accumulated Markdown
/// already contains a GFM table header + delimiter row; non-table streams keep the zero-rebuild
/// `push_str` fast path.
fn should_reparse_streaming_markdown_table(display: &str, delta: &str) -> bool {
    delta.contains('\n') && contains_gfm_table(display)
}

/// Conservative check run once when a streaming message finalizes (`is_streaming: true -> false`).
///
/// Any multi-line message containing `|` (including GFM tables whose final row had no trailing
/// newline) forces one authoritative full reparse on completion.
fn may_contain_markdown_table(text: &str) -> bool {
    text.contains('|') && text.contains('\n')
}

/// Forces `TextViewState` to execute a full from-scratch Markdown reparse of `text` without
/// recreating the `Entity<TextViewState>` (`WO-015`).
///
/// `gpui-base`'s `TextViewState::set_text` returns early when `self.text == text` and redirects
/// to incremental `push_str` whenever `text` starts with `self.text`. Pivoting through a
/// non-prefix intermediate value bypasses both shortcuts:
/// - For `text.len() <= 4 KiB`, `set_text("")` + `set_text(text)` completes synchronously within
///   the same `Entity::update` closure with zero intermediate blank frame.
/// - For `text.len() > 4 KiB`, pivoting through a `text.len() + 1` sentinel stays above the sync
///   replace threshold so the currently painted document is never blanked while the background
///   parser completes the authoritative full replacement.
fn force_full_reparse_text_view(
    tv: &mut TextViewState,
    text: &str,
    cx: &mut Context<TextViewState>,
) {
    if text.is_empty() {
        tv.set_text("", cx);
        return;
    }
    if text.len() <= TEXT_VIEW_SYNC_REPLACE_LIMIT {
        tv.set_text("", cx);
        tv.set_text(text, cx);
    } else {
        let prefix = if text.starts_with('\n') { ' ' } else { '\n' };
        let mut sentinel = String::with_capacity(text.len() + 1);
        sentinel.push(prefix);
        sentinel.push_str(text);
        tv.set_text(&sentinel, cx);
        tv.set_text(text, cx);
    }
}

/// Cached `TextViewState` and source-to-display offset map for one message in the active thread.
pub struct CachedMessageTextView {
    last_used: u64,
    pub state: Entity<TextViewState>,
    pub raw_content: String,
    pub linkified: AnchorLinkifiedMarkdown,
    pub user_markdown: Option<UserMessageMarkdown>,
    pub footnote_normalized: Option<NormalizedFootnoteMarkdown>,
    pub math_normalized: Option<NormalizedMathMarkdown>,
    pub single_tilde_normalized: Option<NormalizedSingleTildeMarkdown>,
    pub single_tilde_escapes: SharedSingleTildeEscapeMap,
    pub is_streaming: bool,
    pub applied_highlight_sig: Vec<(usize, usize, u8)>,
    cached_skill_ranges: Option<(u64, usize, u64, Vec<Range<usize>>)>,
}

/// Pure source-to-display mapping view borrowed from [`CachedMessageTextView`] so selection
/// resolution and fallback range recovery share the exact same implementation in runtime and tests
/// (`WO-167`).
struct SelectionSourceMapping<'a> {
    raw_content: &'a str,
    linkified: &'a AnchorLinkifiedMarkdown,
    user_markdown: Option<&'a UserMessageMarkdown>,
    footnote_normalized: Option<&'a NormalizedFootnoteMarkdown>,
    math_normalized: Option<&'a NormalizedMathMarkdown>,
    single_tilde_normalized: Option<&'a NormalizedSingleTildeMarkdown>,
}

impl<'a> SelectionSourceMapping<'a> {
    fn base_display_text(&self) -> &'a str {
        match self.user_markdown {
            Some(user_md) => &user_md.display,
            None => &self.linkified.display,
        }
    }

    fn pre_math_display_text(&self) -> &'a str {
        match self.footnote_normalized {
            Some(fn_md) => &fn_md.display,
            None => self.base_display_text(),
        }
    }

    fn pre_single_tilde_display_text(&self) -> &'a str {
        match self.math_normalized {
            Some(math_md) => &math_md.display,
            None => self.pre_math_display_text(),
        }
    }

    fn display_text(&self) -> &'a str {
        match self.single_tilde_normalized {
            Some(tilde_md) => &tilde_md.display,
            None => self.pre_single_tilde_display_text(),
        }
    }

    fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        let base_range = match self.user_markdown {
            Some(user_md) => user_md.raw_to_display_range(raw_range),
            None => self.linkified.raw_to_display_range(raw_range),
        };
        let fn_range = match self.footnote_normalized {
            Some(fn_md) => fn_md.raw_to_display_range(base_range),
            None => base_range,
        };
        let math_range = match self.math_normalized {
            Some(math_md) => math_md.raw_to_display_range(fn_range),
            None => fn_range,
        };
        match self.single_tilde_normalized {
            Some(tilde_md) => tilde_md.raw_to_display_range(math_range),
            None => math_range,
        }
    }

    fn display_to_raw_range(&self, display_range: Range<usize>) -> Range<usize> {
        let math_range = match self.single_tilde_normalized {
            Some(tilde_md) => tilde_md
                .display_to_raw_range(display_range, self.pre_single_tilde_display_text().len()),
            None => display_range,
        };
        let fn_range = match self.math_normalized {
            Some(math_md) => {
                math_md.display_to_raw_range(math_range, self.pre_math_display_text().len())
            }
            None => math_range,
        };
        let base_range = match self.footnote_normalized {
            Some(fn_md) => fn_md.display_to_raw_range(fn_range, self.base_display_text().len()),
            None => fn_range,
        };
        match self.user_markdown {
            Some(user_md) => user_md.display_to_raw_range(base_range, self.raw_content.len()),
            None => self
                .linkified
                .display_to_raw_range(base_range, self.raw_content.len()),
        }
    }
}

impl CachedMessageTextView {
    fn source_mapping(&self) -> SelectionSourceMapping<'_> {
        SelectionSourceMapping {
            raw_content: &self.raw_content,
            linkified: &self.linkified,
            user_markdown: self.user_markdown.as_ref(),
            footnote_normalized: self.footnote_normalized.as_ref(),
            math_normalized: self.math_normalized.as_ref(),
            single_tilde_normalized: self.single_tilde_normalized.as_ref(),
        }
    }

    fn pre_math_display_text(&self) -> &str {
        self.source_mapping().pre_math_display_text()
    }

    fn pre_single_tilde_display_text(&self) -> &str {
        self.source_mapping().pre_single_tilde_display_text()
    }

    pub fn display_text(&self) -> &str {
        self.source_mapping().display_text()
    }

    pub fn raw_to_display_range(&self, raw_range: Range<usize>) -> Range<usize> {
        self.source_mapping().raw_to_display_range(raw_range)
    }

    pub fn display_to_raw_range(&self, display_range: Range<usize>) -> Range<usize> {
        self.source_mapping().display_to_raw_range(display_range)
    }
}

/// Applies an incremental streaming delta onto a cached assistant `TextViewState`.
///
/// Keeps the zero-rebuild `TextViewState::push_str` hot path for ordinary prose and standard
/// `$...$` formulas while upgrading cleanly to a full reparse whenever a streaming GFM table
/// receives a newline (`WO-015`), a streaming LaTeX delimiter alters normalized Markdown
/// (`WO-161`), or a single-tilde boundary changes (`WO-170`).
fn apply_streaming_delta_to_entry(
    entry: &mut CachedMessageTextView,
    delta: &str,
    cx: &mut App,
) {
    let prev_ended_with_sensitive = entry
        .raw_content
        .as_bytes()
        .last()
        .is_some_and(|&b| matches!(b, b'$' | b'\\'));
    let prev_display_len = entry.display_text().len();

    entry.raw_content.push_str(delta);
    entry.linkified.display.push_str(delta);
    entry.footnote_normalized = None;
    entry.is_streaming = true;

    let reparse_table = should_reparse_streaming_markdown_table(&entry.linkified.display, delta);
    let check_math = math::may_contain_latex_math(&entry.linkified.display)
        && (math::delta_may_affect_latex_math(delta) || prev_ended_with_sensitive);

    let mut math_recomputed = false;
    let mut math_appended_cleanly = true;

    if check_math {
        math_recomputed = true;
        let next_math = math::normalize_latex_markdown(&entry.linkified.display);
        let next_pre_tilde = match next_math.as_ref() {
            Some(m) => m.display.as_str(),
            None => entry.linkified.display.as_str(),
        };
        math_appended_cleanly = match entry.math_normalized.as_ref() {
            Some(prev) => {
                next_pre_tilde.len() == prev.display.len() + delta.len()
                    && next_pre_tilde.starts_with(prev.display.as_str())
                    && next_pre_tilde.ends_with(delta)
            }
            None => next_math.is_none(),
        };
        entry.math_normalized = next_math;
    } else if let Some(math_md) = entry.math_normalized.as_mut() {
        math_md.display.push_str(delta);
    }

    let pre_tilde_has_tilde = {
        let pre_tilde = match entry.math_normalized.as_ref() {
            Some(m) => m.display.as_str(),
            None => entry.linkified.display.as_str(),
        };
        rich_markdown::may_contain_single_tilde(pre_tilde)
    };
    let check_tilde = (pre_tilde_has_tilde || entry.single_tilde_normalized.is_some())
        && (math_recomputed
            || prev_ended_with_sensitive
            || rich_markdown::delta_may_affect_single_tilde(delta));

    let mut tilde_appended_cleanly = true;
    if check_tilde {
        let next_tilde = {
            let pre_tilde = match entry.math_normalized.as_ref() {
                Some(m) => m.display.as_str(),
                None => entry.linkified.display.as_str(),
            };
            rich_markdown::normalize_single_tilde_strikethrough(pre_tilde)
        };
        let next_display_str = match next_tilde.as_ref() {
            Some(t) => t.display.as_str(),
            None => match entry.math_normalized.as_ref() {
                Some(m) => m.display.as_str(),
                None => entry.linkified.display.as_str(),
            },
        };
        tilde_appended_cleanly = if let Some(prev_tilde) = entry.single_tilde_normalized.as_ref() {
            next_display_str.len() == prev_tilde.display.len() + delta.len()
                && next_display_str.starts_with(prev_tilde.display.as_str())
                && next_display_str.ends_with(delta)
        } else {
            next_tilde.is_none()
                && math_appended_cleanly
                && next_display_str.len() == prev_display_len + delta.len()
                && next_display_str.ends_with(delta)
        };
        entry.single_tilde_normalized = next_tilde;
        entry
            .single_tilde_escapes
            .sync(entry.single_tilde_normalized.as_ref());
    } else if let Some(tilde_md) = entry.single_tilde_normalized.as_mut() {
        tilde_md.display.push_str(delta);
        entry.single_tilde_escapes.extend_display_len(delta.len());
    }

    if reparse_table || !math_appended_cleanly || !tilde_appended_cleanly {
        let owned = entry.display_text().to_string();
        entry.state.update(cx, |tv, cx| {
            force_full_reparse_text_view(tv, &owned, cx);
        });
    } else {
        entry.state.update(cx, |tv, cx| {
            tv.push_str(delta, cx);
        });
    }
}

/// Snapshot of a completed-message selection eligible for creating a new inline annotation.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotatableSelection {
    pub target_item_id: String,
    pub source_range: Range<usize>,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    pub quote: String,
    pub anchor_point: Point<Pixels>,
}

/// Open state of the floating inline annotation input popover.
#[derive(Debug, Clone)]
pub struct PendingAnnotationPopover {
    pub editing_annotation_id: Option<String>,
    pub target_item_id: String,
    pub source_range: Range<usize>,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    pub quote: String,
    pub anchor_point: Point<Pixels>,
}

/// Collected excerpt queued for the isolated `/btw` sidebar explain flow (`WO-120A` / `WO-120B`).
/// Collecting items performs zero network requests; execution is handed off to `WO-120B`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwQueueItem {
    pub id: String,
    pub target_item_id: String,
    pub source_start: usize,
    pub source_end: usize,
    pub quote: String,
    pub source_label: String,
    pub extra_ranges: Vec<AnnotationSourceSpan>,
    /// Optional per-excerpt follow-up question attached before sending (`WO-120B`).
    pub question: String,
}

impl BtwQueueItem {
    pub fn primary_range(&self) -> Range<usize> {
        self.source_start..self.source_end
    }

    pub fn to_jump_annotation(&self) -> DraftAnnotation {
        DraftAnnotation::new(
            self.id.clone(),
            self.target_item_id.clone(),
            self.primary_range(),
            self.quote.clone(),
            "",
        )
        .with_extra_ranges(self.extra_ranges.clone())
    }
}

fn unescape_annotation_field(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn extract_tag_inner<'a>(block: &'a str, open_tag: &str, close_tag: &str) -> Option<&'a str> {
    let start = block.find(open_tag)? + open_tag.len();
    let rest = &block[start..];
    let end = rest.find(close_tag)?;
    Some(rest[..end].trim())
}

fn extract_source_attr(open_header: &str) -> Option<String> {
    let marker = "source=\"";
    let start = open_header.find(marker)? + marker.len();
    let rest = &open_header[start..];
    let end = rest.find('"')?;
    let source = unescape_annotation_field(&rest[..end]);
    (!source.trim().is_empty()).then_some(source)
}

fn strip_optional_header_line(prefix: &str, marker_prefix: &str) -> String {
    let trimmed_end = prefix.trim_end();
    if let Some(pos) = trimmed_end.rfind('\n') {
        let last_line = trimmed_end[pos + 1..].trim();
        if last_line.starts_with(marker_prefix) {
            return trimmed_end[..pos].trim_end().to_string();
        }
    } else if trimmed_end.trim().starts_with(marker_prefix) {
        return String::new();
    }
    trimmed_end.to_string()
}

/// Gracefully parses legacy user message content that still contains raw packed
/// `[Inline Annotations ...]<user_annotations>...</user_annotations>` or
/// `[Referenced Excerpts ...]<referenced_excerpts>...</referenced_excerpts>` XML blocks
/// (for example historical remote messages sent before structured passthrough in `WO-120A`).
///
/// Returns `Some((clean_user_body, parsed_annotations))` when at least one valid legacy XML block
/// was found; returns `None` for normal user messages so zero overhead is added.
pub fn parse_legacy_xml_annotations_for_display(
    raw_content: &str,
) -> Option<(String, Vec<DraftAnnotation>)> {
    if !raw_content.contains("<user_annotations>") && !raw_content.contains("<referenced_excerpts>") {
        return None;
    }

    let mut remaining = raw_content.to_string();
    let mut parsed: Vec<DraftAnnotation> = Vec::new();
    let mut seq = 1usize;

    // 1. Parse optional `<referenced_excerpts>...</referenced_excerpts>` block (pure quote refs).
    if let Some(open_pos) = remaining.find("<referenced_excerpts>")
        && let Some(rel_close) = remaining[open_pos..].find("</referenced_excerpts>")
    {
        let close_end = open_pos + rel_close + "</referenced_excerpts>".len();
        let block = &remaining[open_pos + "<referenced_excerpts>".len()..open_pos + rel_close];
        let mut cursor = 0usize;
        while let Some(ex_rel) = block[cursor..].find("<excerpt") {
            let ex_start = cursor + ex_rel;
            let Some(gt_rel) = block[ex_start..].find('>') else {
                break;
            };
            let header = &block[ex_start..ex_start + gt_rel + 1];
            let body_start = ex_start + gt_rel + 1;
            let Some(end_rel) = block[body_start..].find("</excerpt>") else {
                break;
            };
            let quote = unescape_annotation_field(block[body_start..body_start + end_rel].trim());
            let target_id = extract_source_attr(header)
                .map(|src| format!("file-preview:{src}"))
                .unwrap_or_else(|| format!("legacy-quote-{seq}"));
            if !quote.is_empty() {
                parsed.push(DraftAnnotation::new(
                    format!("legacy-ann-{seq}"),
                    target_id,
                    0..0,
                    quote,
                    "",
                ));
                seq += 1;
            }
            cursor = body_start + end_rel + "</excerpt>".len();
        }
        let before = strip_optional_header_line(&remaining[..open_pos], "[Referenced Excerpts");
        let after = remaining[close_end..].trim_start();
        remaining = match (before.is_empty(), after.is_empty()) {
            (true, true) => String::new(),
            (true, false) => after.to_string(),
            (false, true) => before,
            (false, false) => format!("{before}\n\n{after}"),
        };
    }

    // 2. Parse `<user_annotations>...</user_annotations>` block.
    if let Some(open_pos) = remaining.find("<user_annotations>")
        && let Some(rel_close) = remaining[open_pos..].find("</user_annotations>")
    {
        let close_end = open_pos + rel_close + "</user_annotations>".len();
        let block = &remaining[open_pos + "<user_annotations>".len()..open_pos + rel_close];
        let mut cursor = 0usize;
        while let Some(ann_rel) = block[cursor..].find("<annotation") {
            let ann_start = cursor + ann_rel;
            let Some(gt_rel) = block[ann_start..].find('>') else {
                break;
            };
            let header = &block[ann_start..ann_start + gt_rel + 1];
            let body_start = ann_start + gt_rel + 1;
            let Some(end_rel) = block[body_start..].find("</annotation>") else {
                break;
            };
            let ann_body = &block[body_start..body_start + end_rel];
            let quote = extract_tag_inner(ann_body, "<quoted_excerpt>", "</quoted_excerpt>")
                .map(unescape_annotation_field)
                .unwrap_or_default();
            let note = extract_tag_inner(ann_body, "<annotation_note>", "</annotation_note>")
                .map(unescape_annotation_field)
                .unwrap_or_default();
            let target_id = extract_source_attr(header)
                .map(|src| format!("file-preview:{src}"))
                .unwrap_or_else(|| format!("legacy-target-{seq}"));
            if !quote.is_empty() || !note.is_empty() {
                parsed.push(DraftAnnotation::new(
                    format!("legacy-ann-{seq}"),
                    target_id,
                    0..0,
                    quote,
                    note,
                ));
                seq += 1;
            }
            cursor = body_start + end_rel + "</annotation>".len();
        }
        let before = strip_optional_header_line(&remaining[..open_pos], "[Inline Annotations");
        let after = remaining[close_end..].trim_start();
        remaining = match (before.is_empty(), after.is_empty()) {
            (true, true) => String::new(),
            (true, false) => after.to_string(),
            (false, true) => before,
            (false, false) => format!("{before}\n\n{after}"),
        };
    }

    if parsed.is_empty() {
        None
    } else {
        Some((remaining.trim().to_string(), parsed))
    }
}

/// Partitions a slice of `DraftAnnotation` into `(pure_quotes, numbered_noted_annotations)`,
/// assigning 1-based `#1..#N` indices strictly to noted annotations so deletion renumbers
/// contiguously and matches LLM `[#N]` anchors 1:1 (`WO-120A`).
pub fn partition_quotes_and_noted_annotations(
    annotations: &[DraftAnnotation],
) -> (Vec<&DraftAnnotation>, Vec<(usize, &DraftAnnotation)>) {
    let mut quotes = Vec::new();
    let mut noted = Vec::new();
    for ann in annotations {
        if ann.is_quote_only() {
            quotes.push(ann);
        } else {
            let num = noted.len() + 1;
            noted.push((num, ann));
        }
    }
    (quotes, noted)
}

/// Resolves the effective display `(clean_body, annotations)` for a `UserMessage`, seamlessly
/// upgrading legacy raw-XML messages into structured annotations when `stored_annotations` is empty.
pub fn resolve_display_user_message_annotations(
    content: &str,
    stored_annotations: &[DraftAnnotation],
) -> (String, Vec<DraftAnnotation>) {
    if !stored_annotations.is_empty() {
        return (content.to_string(), stored_annotations.to_vec());
    }
    if let Some((clean_body, parsed)) = parse_legacy_xml_annotations_for_display(content) {
        (clean_body, parsed)
    } else {
        (content.to_string(), Vec::new())
    }
}

/// Resolves the 1-based numbered noted annotations preceding `assistant_item_id`, skipping pure
/// quote-only references and falling back to legacy XML parsing when needed (`WO-120A`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn resolve_numbered_assistant_annotations(
    transcript: &[TranscriptItem],
    assistant_item_id: &str,
) -> Vec<DraftAnnotation> {
    let Some(assistant_idx) = transcript
        .iter()
        .rposition(|item| item.id() == assistant_item_id)
    else {
        return Vec::new();
    };
    for item in transcript[..assistant_idx].iter().rev() {
        if let TranscriptItem::UserMessage {
            content,
            annotations,
            ..
        } = item
        {
            let (_, effective) = resolve_display_user_message_annotations(content, annotations);
            return effective
                .into_iter()
                .filter(|ann| !ann.is_quote_only())
                .collect();
        }
    }
    Vec::new()
}

const TEXT_VIEW_CAPACITY: usize = 64;

/// Weakly tracked nested selectable `TextViewState` mounted inside a custom Markdown block
/// (such as an inline GFM table or titled callout) for a cached message (`WO-167`).
struct NestedMessageTextView {
    span: Option<Range<usize>>,
    state: WeakEntity<TextViewState>,
}

/// Pre-indexed submitted annotation span targeting a specific transcript message or preview document
/// (`WO-183`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmittedAnnotationSpan {
    pub annotation_id: String,
    pub range: Range<usize>,
}

fn hash_str_bytes(s: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.len().hash(&mut hasher);
    s.hash(&mut hasher);
    hasher.finish()
}

fn hash_str_edges(s: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let bytes = s.as_bytes();
    bytes.len().hash(&mut hasher);
    if bytes.len() <= 64 {
        bytes.hash(&mut hasher);
    } else {
        bytes[..32].hash(&mut hasher);
        bytes[bytes.len() - 32..].hash(&mut hasher);
    }
    hasher.finish()
}

fn hash_skill_names(names: &BTreeSet<String>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    names.len().hash(&mut hasher);
    for name in names {
        name.hash(&mut hasher);
    }
    hasher.finish()
}

fn tool_status_tag(status: workbench_core::model::ToolStatus) -> u8 {
    match status {
        workbench_core::model::ToolStatus::Running => 1,
        workbench_core::model::ToolStatus::Succeeded => 2,
        workbench_core::model::ToolStatus::Failed => 3,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexedItemSig {
    id: String,
    kind: u8,
    content_len: usize,
    aux_len: usize,
    aux_hash: u64,
    flags: u8,
}

impl IndexedItemSig {
    fn from_item(item: &TranscriptItem) -> Self {
        let (kind, content_len, aux_len, aux_hash, flags) = Self::raw_fields(item);
        Self {
            id: item.id().to_string(),
            kind,
            content_len,
            aux_len,
            aux_hash,
            flags,
        }
    }

    fn raw_fields(item: &TranscriptItem) -> (u8, usize, usize, u64, u8) {
        match item {
            TranscriptItem::UserMessage {
                content,
                references,
                annotations,
                images,
                ..
            } => {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                hash_str_edges(content).hash(&mut h);
                references.len().hash(&mut h);
                images.len().hash(&mut h);
                annotations.len().hash(&mut h);
                if let Some(first) = annotations.first() {
                    first.id.hash(&mut h);
                    first.target_item_id.hash(&mut h);
                    first.source_start.hash(&mut h);
                    first.source_end.hash(&mut h);
                    first.note.len().hash(&mut h);
                    first.extra_ranges.len().hash(&mut h);
                }
                if annotations.len() > 1
                    && let Some(last) = annotations.last()
                {
                    last.id.hash(&mut h);
                    last.target_item_id.hash(&mut h);
                    last.source_start.hash(&mut h);
                    last.source_end.hash(&mut h);
                    last.note.len().hash(&mut h);
                    last.extra_ranges.len().hash(&mut h);
                }
                (0, content.len(), annotations.len(), h.finish(), 0)
            }
            TranscriptItem::AssistantMessage {
                content,
                blocks,
                is_streaming,
                ..
            } => (
                1,
                content.len(),
                blocks.len(),
                hash_str_edges(content),
                u8::from(*is_streaming),
            ),
            TranscriptItem::ToolCall(rec) => {
                let (payload_len, payload_hash) = match &rec.payload {
                    workbench_core::model::ToolPayload::Diff { files } => {
                        let confirmed = files.iter().filter(|f| f.confirmed).count();
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        confirmed.hash(&mut h);
                        if let Some(last) = files.last() {
                            last.path.hash(&mut h);
                            last.confirmed.hash(&mut h);
                        }
                        (files.len(), h.finish())
                    }
                    workbench_core::model::ToolPayload::Command { output, .. } => {
                        (output.len(), 0)
                    }
                    workbench_core::model::ToolPayload::ReadResult { path, preview, .. } => {
                        (path.len().saturating_add(preview.len()), 0)
                    }
                    workbench_core::model::ToolPayload::Text { detail } => (detail.len(), 0),
                };
                (
                    2,
                    rec.summary.len(),
                    payload_len,
                    payload_hash,
                    tool_status_tag(rec.status),
                )
            }
            TranscriptItem::Interaction { card, .. } => (
                3,
                card.summary.len(),
                0,
                0,
                u8::from(card.is_pending()),
            ),
            TranscriptItem::SystemNotice { content, .. } => {
                (4, content.len(), 0, hash_str_edges(content), 0)
            }
        }
    }

    fn matches(&self, item: &TranscriptItem) -> bool {
        if self.id.as_str() != item.id() {
            return false;
        }
        let (kind, content_len, aux_len, aux_hash, flags) = Self::raw_fields(item);
        self.kind == kind
            && self.content_len == content_len
            && self.aux_len == aux_len
            && self.aux_hash == aux_hash
            && self.flags == flags
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TranscriptIndexFingerprint {
    transcript_revision: u64,
    thread_id: String,
    transcript_len: usize,
    total_transcript_items: usize,
    archived_pages_len: usize,
    archived_page_count: usize,
    earliest_loaded_seq: Option<i64>,
    latest_loaded_seq: Option<i64>,
    updated_at_ms: i64,
    turn_changes_len: usize,
    first_sig: Option<IndexedItemSig>,
    mid_sig: Option<IndexedItemSig>,
    tail_sigs: [Option<IndexedItemSig>; 4],
}

impl TranscriptIndexFingerprint {
    fn from_thread(thread: &ThreadSummary, transcript_revision: u64) -> Self {
        let len = thread.transcript.len();
        let first_sig = thread.transcript.first().map(IndexedItemSig::from_item);
        let mid_sig = (len >= 3)
            .then(|| thread.transcript.get(len / 2))
            .flatten()
            .map(IndexedItemSig::from_item);
        let tail_start = len.saturating_sub(4);
        let mut tail_sigs: [Option<IndexedItemSig>; 4] = [None, None, None, None];
        for (slot, item) in thread.transcript[tail_start..].iter().enumerate() {
            tail_sigs[slot] = Some(IndexedItemSig::from_item(item));
        }
        Self {
            transcript_revision,
            thread_id: thread.id.clone(),
            transcript_len: len,
            total_transcript_items: thread.total_transcript_items,
            archived_pages_len: thread.archived_history_pages.len(),
            archived_page_count: thread.archived_history_page_count(),
            earliest_loaded_seq: thread.earliest_loaded_seq,
            latest_loaded_seq: thread.latest_loaded_seq,
            updated_at_ms: thread.updated_at_ms,
            turn_changes_len: thread.turn_changes.len(),
            first_sig,
            mid_sig,
            tail_sigs,
        }
    }

    fn matches(&self, thread: &ThreadSummary, transcript_revision: u64) -> bool {
        let len = thread.transcript.len();
        if self.transcript_revision != transcript_revision
            || self.thread_id != thread.id
            || self.transcript_len != len
            || self.total_transcript_items != thread.total_transcript_items
            || self.archived_pages_len != thread.archived_history_pages.len()
            || self.archived_page_count != thread.archived_history_page_count()
            || self.earliest_loaded_seq != thread.earliest_loaded_seq
            || self.latest_loaded_seq != thread.latest_loaded_seq
            || self.updated_at_ms != thread.updated_at_ms
            || self.turn_changes_len != thread.turn_changes.len()
        {
            return false;
        }
        let matches_opt = |sig: &Option<IndexedItemSig>, item: Option<&TranscriptItem>| match (
            sig, item,
        ) {
            (Some(s), Some(it)) => s.matches(it),
            (None, None) => true,
            _ => false,
        };
        if !matches_opt(&self.first_sig, thread.transcript.first()) {
            return false;
        }
        let mid_item = (len >= 3).then(|| thread.transcript.get(len / 2)).flatten();
        if !matches_opt(&self.mid_sig, mid_item) {
            return false;
        }
        let tail_start = len.saturating_sub(4);
        let tail = &thread.transcript[tail_start..];
        for (slot, sig) in self.tail_sigs.iter().enumerate() {
            if !matches_opt(sig, tail.get(slot)) {
                return false;
            }
        }
        true
    }
}

/// Thread-level lazily rebuilt O(1) lookup index eliminating per-frame full-transcript scans in
/// `retain_thread_items`, `sync_range_highlights_with_skills`, `inspect_annotatable_selection`,
/// and `resolve_numbered_assistant_annotations` (`WO-183`).
struct TranscriptCachedIndex {
    fingerprint: TranscriptIndexFingerprint,
    item_index_by_id: HashMap<String, usize>,
    streaming_item_ids: Vec<String>,
    submitted_annotations_by_target: HashMap<String, Vec<SubmittedAnnotationSpan>>,
    submitted_targets_by_ann_id: HashMap<String, Vec<String>>,
    numbered_assistant_annotations: HashMap<String, Arc<Vec<DraftAnnotation>>>,
    has_user_message_slash: bool,
    confirmed_transcript_diff_count: usize,
}

impl TranscriptCachedIndex {
    fn build(thread: &ThreadSummary, transcript_revision: u64) -> Self {
        let fingerprint = TranscriptIndexFingerprint::from_thread(thread, transcript_revision);
        let len = thread.transcript.len();
        let mut item_index_by_id = HashMap::with_capacity(len);
        let mut streaming_item_ids = Vec::new();
        let mut submitted_annotations_by_target: HashMap<String, Vec<SubmittedAnnotationSpan>> =
            HashMap::new();
        let mut submitted_targets_by_ann_id: HashMap<String, Vec<String>> = HashMap::new();
        let mut numbered_assistant_annotations: HashMap<String, Arc<Vec<DraftAnnotation>>> =
            HashMap::new();
        let mut has_user_message_slash = false;
        let mut confirmed_diff_paths: HashSet<&str> = HashSet::new();
        let mut current_turn_noted: Option<Arc<Vec<DraftAnnotation>>> = None;

        for (idx, item) in thread.transcript.iter().enumerate() {
            item_index_by_id.insert(item.id().to_string(), idx);
            match item {
                TranscriptItem::UserMessage {
                    content,
                    annotations,
                    ..
                } => {
                    if !has_user_message_slash && content.contains('/') {
                        has_user_message_slash = true;
                    }
                    for ann in annotations {
                        for (tid, range) in ann.all_spans() {
                            if range.start < range.end {
                                submitted_annotations_by_target
                                    .entry(tid.to_string())
                                    .or_default()
                                    .push(SubmittedAnnotationSpan {
                                        annotation_id: ann.id.clone(),
                                        range,
                                    });
                                let targets = submitted_targets_by_ann_id
                                    .entry(ann.id.clone())
                                    .or_default();
                                if !targets.iter().any(|existing| existing == tid) {
                                    targets.push(tid.to_string());
                                }
                            }
                        }
                    }
                    if !annotations.is_empty()
                        || content.contains("<user_annotations>")
                        || content.contains("<referenced_excerpts>")
                    {
                        let (_, effective) =
                            resolve_display_user_message_annotations(content, annotations);
                        let noted: Vec<DraftAnnotation> = effective
                            .into_iter()
                            .filter(|ann| !ann.is_quote_only())
                            .collect();
                        current_turn_noted = (!noted.is_empty()).then(|| Arc::new(noted));
                    } else {
                        current_turn_noted = None;
                    }
                }
                TranscriptItem::AssistantMessage {
                    id, is_streaming, ..
                } => {
                    if *is_streaming {
                        streaming_item_ids.push(id.clone());
                    }
                    if let Some(ref noted) = current_turn_noted {
                        numbered_assistant_annotations.insert(id.clone(), Arc::clone(noted));
                    } else {
                        numbered_assistant_annotations.remove(id.as_str());
                    }
                }
                TranscriptItem::ToolCall(tool) => {
                    if tool.status.is_succeeded()
                        && let workbench_core::model::ToolPayload::Diff { files } = &tool.payload
                    {
                        for file in files {
                            if file.confirmed {
                                confirmed_diff_paths.insert(file.path.as_str());
                            }
                        }
                    }
                }
                TranscriptItem::Interaction { .. } | TranscriptItem::SystemNotice { .. } => {}
            }
        }

        Self {
            fingerprint,
            item_index_by_id,
            streaming_item_ids,
            submitted_annotations_by_target,
            submitted_targets_by_ann_id,
            numbered_assistant_annotations,
            has_user_message_slash,
            confirmed_transcript_diff_count: confirmed_diff_paths.len(),
        }
    }
}

/// Per-active-thread cache of `Entity<TextViewState>` instances.
///
/// Strictly evicted whenever switching threads (in lockstep with
/// `WorkbenchStore::evict_inactive_thread_caches`) so inactive threads hold zero GPUI text-view
/// entities or highlight caches in memory.
#[derive(Default)]
pub struct TranscriptTextViewCache {
    active_thread_id: Option<String>,
    entries: HashMap<String, CachedMessageTextView>,
    nested_views: HashMap<String, Vec<NestedMessageTextView>>,
    clock: u64,
    protected_items: HashSet<String>,
    transcript_index: RefCell<Option<TranscriptCachedIndex>>,
    retained_fingerprint: Option<TranscriptIndexFingerprint>,
    has_unverified_entries: bool,
    current_transcript_revision: Cell<u64>,
    index_rebuild_count: Cell<u64>,
    retain_prune_count: Cell<u64>,
}

impl TranscriptTextViewCache {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, item_id: &str) -> Option<&CachedMessageTextView> {
        self.entries.get(item_id)
    }

    /// Registers a nested selectable `TextViewState` (inline GFM table / titled callout body)
    /// owned by `item_id` so `inspect_annotatable_selection` and LRU protection account for it
    /// (`WO-167`). Automatically prunes dropped entities and deduplicates by `EntityId`.
    pub fn register_nested_text_view(
        &mut self,
        item_id: &str,
        span: Option<Range<usize>>,
        state: WeakEntity<TextViewState>,
    ) {
        let target_id = state.entity_id();
        let views = self.nested_views.entry(item_id.to_string()).or_default();
        views.retain(|existing| existing.state.upgrade().is_some());
        if let Some(existing) = views
            .iter_mut()
            .find(|existing| existing.state.entity_id() == target_id)
        {
            existing.span = span;
        } else {
            views.push(NestedMessageTextView { span, state });
            let known = self
                .transcript_index
                .borrow()
                .as_ref()
                .is_some_and(|idx| idx.item_index_by_id.contains_key(item_id));
            if !known {
                self.has_unverified_entries = true;
            }
        }
    }

    /// Synchronizes the monotonic `WorkbenchStore::transcript_revision` so O(1) fingerprints
    /// invalidate deterministically even on in-place mid-transcript mutations (`WO-183` R-1).
    #[inline]
    pub fn set_transcript_revision(&self, revision: u64) {
        self.current_transcript_revision.set(revision);
    }

    /// Ensures the thread-level O(1) lookup index matches `thread`, rebuilding once in O(N) only
    /// when `TranscriptIndexFingerprint` changes (`WO-183`).
    fn ensure_transcript_index(&self, thread: &ThreadSummary) -> bool {
        let revision = self.current_transcript_revision.get();
        {
            let index = self.transcript_index.borrow();
            if index
                .as_ref()
                .is_some_and(|cached| cached.fingerprint.matches(thread, revision))
            {
                return false;
            }
        }
        let rebuilt = TranscriptCachedIndex::build(thread, revision);
        *self.transcript_index.borrow_mut() = Some(rebuilt);
        self.index_rebuild_count
            .set(self.index_rebuild_count.get().saturating_add(1));
        true
    }

    #[cfg(test)]
    pub(crate) fn index_rebuild_count(&self) -> u64 {
        self.index_rebuild_count.get()
    }

    #[cfg(test)]
    pub(crate) fn retain_prune_count(&self) -> u64 {
        self.retain_prune_count.get()
    }

    /// O(1) cached lookup replacing per-row `resolve_numbered_assistant_annotations` transcript
    /// scans inside `gpui::list` (`WO-183`).
    pub fn numbered_assistant_annotations(
        &self,
        thread: &ThreadSummary,
        assistant_item_id: &str,
    ) -> Vec<DraftAnnotation> {
        self.ensure_transcript_index(thread);
        self.transcript_index
            .borrow()
            .as_ref()
            .and_then(|idx| idx.numbered_assistant_annotations.get(assistant_item_id))
            .map(|list| list.as_ref().clone())
            .unwrap_or_default()
    }

    /// O(1) cached lookup of submitted annotation spans targeting `target_item_id` (used by
    /// right-panel file/Artifact previews to avoid per-frame transcript scans, `WO-183`).
    pub fn submitted_annotations_for_target(
        &self,
        thread: &ThreadSummary,
        target_item_id: &str,
    ) -> Vec<SubmittedAnnotationSpan> {
        self.ensure_transcript_index(thread);
        self.transcript_index
            .borrow()
            .as_ref()
            .and_then(|idx| idx.submitted_annotations_by_target.get(target_item_id))
            .cloned()
            .unwrap_or_default()
    }

    /// O(1) cached lookup of a transcript item's latest index in `thread.transcript` (`WO-183`).
    pub fn find_item_index(&self, thread: &ThreadSummary, item_id: &str) -> Option<usize> {
        self.ensure_transcript_index(thread);
        self.transcript_index
            .borrow()
            .as_ref()
            .and_then(|idx| idx.item_index_by_id.get(item_id).copied())
    }

    /// O(1) cached check for whether any `UserMessage` in `thread.transcript` contains `/`
    /// (used to trigger lazy skill discovery once without per-frame transcript scans, `WO-183`).
    pub fn has_user_message_slash(&self, thread: &ThreadSummary) -> bool {
        self.ensure_transcript_index(thread);
        self.transcript_index
            .borrow()
            .as_ref()
            .is_some_and(|idx| idx.has_user_message_slash)
    }

    /// O(1) cached confirmed diff file count across `thread.transcript` when `turn_changes` is
    /// empty (`WO-183`).
    pub fn confirmed_transcript_diff_count(&self, thread: &ThreadSummary) -> usize {
        self.ensure_transcript_index(thread);
        self.transcript_index
            .borrow()
            .as_ref()
            .map_or(0, |idx| idx.confirmed_transcript_diff_count)
    }

    /// Releases every cached `Entity<TextViewState>` when switching threads (or entering empty
    /// state), guaranteeing zero leaks across repeated thread switches (`V3-11`).
    pub fn evict_for_thread_switch(&mut self, next_thread_id: Option<String>) -> usize {
        let evicted = self.entries.len();
        self.entries.clear();
        self.nested_views.clear();
        self.protected_items.clear();
        self.transcript_index.borrow_mut().take();
        self.retained_fingerprint = None;
        self.has_unverified_entries = false;
        self.active_thread_id = next_thread_id;
        evicted
    }

    /// Drops cached entries whose message IDs are no longer in `thread` (for example after resync).
    /// Uses an O(1) transcript fingerprint fast path so steady-state frames and scrolling never
    /// scan `thread.transcript` (`WO-183`).
    pub fn retain_thread_items(&mut self, thread: &ThreadSummary) {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            self.evict_for_thread_switch(Some(thread.id.clone()));
            return;
        }
        let revision = self.current_transcript_revision.get();
        if !self.has_unverified_entries
            && self
                .retained_fingerprint
                .as_ref()
                .is_some_and(|fp| fp.matches(thread, revision))
        {
            return;
        }
        self.ensure_transcript_index(thread);
        let next_fp = {
            let index_ref = self.transcript_index.borrow();
            let Some(index) = index_ref.as_ref() else {
                return;
            };
            self.entries
                .retain(|id, _| index.item_index_by_id.contains_key(id));
            self.nested_views
                .retain(|id, _| index.item_index_by_id.contains_key(id));
            index.fingerprint.clone()
        };
        self.retained_fingerprint = Some(next_fp);
        self.has_unverified_entries = false;
        self.retain_prune_count
            .set(self.retain_prune_count.get().saturating_add(1));
    }

    // A long selection may temporarily exceed the budget. Never detach a view
    // participating in a selection (including `Unmapped` or nested-table selections),
    // live stream, annotation or search jump. Do not pin an unselected off-screen view
    // merely because of a stale `is_selecting` flag (`WO-167`).
    fn trim(&mut self, limit: usize, cx: &App) {
        while self.entries.len() > limit {
            let candidate = self
                .entries
                .iter()
                .filter(|(id, entry)| {
                    if self.protected_items.contains(*id) {
                        return false;
                    }
                    let view = entry.state.read(cx);
                    let has_primary_selection = view.selected_source_range().is_some()
                        || !view.selected_text().trim().is_empty();
                    let has_nested_selection = self.nested_views.get(*id).is_some_and(|views| {
                        views.iter().any(|nested| {
                            nested.state.upgrade().is_some_and(|entity| {
                                let nv = entity.read(cx);
                                nv.selected_source_range().is_some()
                                    || !nv.selected_text().trim().is_empty()
                            })
                        })
                    });
                    !has_primary_selection && !has_nested_selection
                })
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(id, _)| id.clone());
            let Some(id) = candidate else { break };
            self.entries.remove(&id);
            self.nested_views.remove(&id);
        }
    }

    fn touch(&mut self, thread_id: &str, item_id: &str, cx: &App) {
        if self.active_thread_id.as_deref() != Some(thread_id) {
            self.evict_for_thread_switch(Some(thread_id.to_string()));
        }
        self.clock += 1;
        if let Some(entry) = self.entries.get_mut(item_id) {
            entry.last_used = self.clock;
        } else {
            self.trim(TEXT_VIEW_CAPACITY - 1, cx);
        }
    }

    pub fn finish_frame(&mut self, popover: Option<&PendingAnnotationPopover>, cx: &App) {
        if let Some(popover) = popover {
            self.protected_items.insert(popover.target_item_id.clone());
            self.protected_items.extend(
                popover
                    .extra_ranges
                    .iter()
                    .map(|span| span.target_item_id.clone()),
            );
        }
        self.trim(TEXT_VIEW_CAPACITY, cx);
    }

    /// Appends a streaming delta directly via `TextViewState::push_str` without rebuilding the
    /// entity or reparsing earlier blocks from scratch, except when a streaming GFM table receives
    /// a newline delta (`WO-015`), in which case it forces a full reparse so table rows cannot
    /// fracture into plain paragraphs mid-stream.
    pub fn push_stream_delta(&mut self, item_id: &str, delta: &str, cx: &mut App) -> bool {
        if delta.is_empty() {
            return false;
        }
        let Some(entry) = self.entries.get_mut(item_id) else {
            return false;
        };
        if entry.user_markdown.is_some() {
            return false;
        }
        if !self.protected_items.contains(item_id) {
            self.protected_items.insert(item_id.to_owned());
        }
        apply_streaming_delta_to_entry(entry, delta, cx);
        true
    }

    /// Lazily creates or updates the line-break-preserving `Entity<TextViewState>` for one
    /// `TranscriptItem::UserMessage` in the active thread (`WO-013`).
    pub fn ensure_user_message(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        self.touch(thread_id, item_id, cx);

        if let Some(entry) = self.entries.get_mut(item_id) {
            if entry.raw_content == raw_content && !entry.is_streaming && entry.user_markdown.is_some()
            {
                return entry.state.clone();
            }
            let next_user_md = format_user_message_markdown(raw_content);
            let next_footnote = rich_markdown::normalize_unreferenced_footnotes(&next_user_md.display);
            let pre_math = match next_footnote.as_ref() {
                Some(f) => f.display.as_str(),
                None => next_user_md.display.as_str(),
            };
            let next_math = math::normalize_latex_markdown(pre_math);
            let pre_tilde = match next_math.as_ref() {
                Some(m) => m.display.as_str(),
                None => pre_math,
            };
            let next_single_tilde = rich_markdown::normalize_single_tilde_strikethrough(pre_tilde);
            let next_display = match next_single_tilde.as_ref() {
                Some(t) => t.display.clone(),
                None => pre_tilde.to_string(),
            };
            let display_changed = next_display != entry.display_text();
            entry.raw_content = raw_content.to_string();
            entry.is_streaming = false;
            entry.linkified = AnchorLinkifiedMarkdown::unchanged("");
            entry.user_markdown = Some(next_user_md);
            entry.footnote_normalized = next_footnote;
            entry.math_normalized = next_math;
            entry.single_tilde_normalized = next_single_tilde;
            entry
                .single_tilde_escapes
                .sync(entry.single_tilde_normalized.as_ref());
            entry.cached_skill_ranges = None;
            if display_changed {
                entry.applied_highlight_sig.clear();
                entry.state.update(cx, |tv, cx| {
                    tv.set_text(&next_display, cx);
                });
            }
            return entry.state.clone();
        }

        let user_md = format_user_message_markdown(raw_content);
        let footnote_normalized = rich_markdown::normalize_unreferenced_footnotes(&user_md.display);
        let pre_math = match footnote_normalized.as_ref() {
            Some(f) => f.display.as_str(),
            None => user_md.display.as_str(),
        };
        let math_normalized = math::normalize_latex_markdown(pre_math);
        let pre_tilde = match math_normalized.as_ref() {
            Some(m) => m.display.as_str(),
            None => pre_math,
        };
        let single_tilde_normalized =
            rich_markdown::normalize_single_tilde_strikethrough(pre_tilde);
        let initial_display = match single_tilde_normalized.as_ref() {
            Some(t) => t.display.clone(),
            None => pre_tilde.to_string(),
        };
        let single_tilde_escapes =
            SharedSingleTildeEscapeMap::from_normalized(single_tilde_normalized.as_ref());
        let state = cx.new(|cx| {
            TextViewState::markdown(&initial_display, cx)
                .selectable(true)
                .hit_testable(true)
        });
        self.entries.insert(
            item_id.to_string(),
            CachedMessageTextView {
                last_used: self.clock,
                state: state.clone(),
                raw_content: raw_content.to_string(),
                linkified: AnchorLinkifiedMarkdown::unchanged(""),
                user_markdown: Some(user_md),
                footnote_normalized,
                math_normalized,
                single_tilde_normalized,
                single_tilde_escapes,
                is_streaming: false,
                applied_highlight_sig: Vec::new(),
                cached_skill_ranges: None,
            },
        );
        if !self
            .transcript_index
            .borrow()
            .as_ref()
            .is_some_and(|idx| idx.item_index_by_id.contains_key(item_id))
        {
            self.has_unverified_entries = true;
        }
        state
    }

    /// Lazily creates or updates the `Entity<TextViewState>` for one message in the active thread.
    ///
    /// - Streaming appends call `TextViewState::push_str` (zero full rebuild).
    /// - Finalized assistant messages with valid `[#N]` anchors rewrite only prose anchor tokens
    ///   while keeping exact bidirectional byte-offset mapping for highlights and selections.
    /// - Existing `UserMessage` entries created via [`Self::ensure_user_message`] keep their
    ///   line-break-preserving formatting when touched by generic jump/reveal callers.
    pub fn ensure_message(
        &mut self,
        thread_id: &str,
        item_id: &str,
        raw_content: &str,
        is_streaming: bool,
        anchor_max_index: usize,
        cx: &mut App,
    ) -> Entity<TextViewState> {
        self.touch(thread_id, item_id, cx);
        if is_streaming && !self.protected_items.contains(item_id) {
            self.protected_items.insert(item_id.to_owned());
        }

        if !is_streaming
            && anchor_max_index == 0
            && self
                .entries
                .get(item_id)
                .is_some_and(|entry| entry.user_markdown.is_some())
        {
            return self.ensure_user_message(thread_id, item_id, raw_content, cx);
        }

        let effective_anchor_max = if is_streaming { 0 } else { anchor_max_index };

        if let Some(entry) = self.entries.get_mut(item_id) {
            // Fast path: unchanged raw content and streaming/anchor status.
            if entry.user_markdown.is_none()
                && entry.raw_content == raw_content
                && entry.is_streaming == is_streaming
            {
                if effective_anchor_max == 0 && entry.linkified.edits.is_empty() {
                    return entry.state.clone();
                }
                let expected =
                    linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
                if expected.display == entry.linkified.display {
                    return entry.state.clone();
                }
                entry.linkified = expected;
                entry.footnote_normalized = if is_streaming {
                    None
                } else {
                    rich_markdown::normalize_unreferenced_footnotes(&entry.linkified.display)
                };
                entry.math_normalized = math::normalize_latex_markdown(entry.pre_math_display_text());
                entry.single_tilde_normalized = rich_markdown::normalize_single_tilde_strikethrough(
                    entry.pre_single_tilde_display_text(),
                );
                entry
                    .single_tilde_escapes
                    .sync(entry.single_tilde_normalized.as_ref());
                entry.applied_highlight_sig.clear();
                let next_display = entry.display_text().to_string();
                entry.state.update(cx, |tv, cx| {
                    tv.set_text(&next_display, cx);
                });
                return entry.state.clone();
            }

            // Streaming append fast path: extend incrementally via `push_str`, except when a
            // streaming GFM table receives a newline delta (`WO-015`), a streaming LaTeX
            // delimiter alters normalized Markdown (`WO-161`), or a single-tilde boundary changes
            // (`WO-170`).
            if is_streaming
                && entry.user_markdown.is_none()
                && entry.linkified.edits.is_empty()
                && !entry.raw_content.is_empty()
                && let Some(delta) = raw_content.strip_prefix(entry.raw_content.as_str())
            {
                apply_streaming_delta_to_entry(entry, delta, cx);
                return entry.state.clone();
            }

            // Full update (e.g., stream finished and anchors became eligible, or text replaced).
            // When finalizing a streamed message that may contain a Markdown table (`WO-015`),
            // LaTeX math (`WO-161`), or WO-163 rich Markdown blocks (Mermaid/SVG/Callout/Footnote/Diff),
            // force one authoritative full reparse even if `display_changed == false`.
            let was_streaming = entry.is_streaming;
            let next_linkified =
                linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
            let next_footnote = if is_streaming {
                None
            } else {
                rich_markdown::normalize_unreferenced_footnotes(&next_linkified.display)
            };
            let pre_math = match next_footnote.as_ref() {
                Some(f) => f.display.as_str(),
                None => next_linkified.display.as_str(),
            };
            let next_math = math::normalize_latex_markdown(pre_math);
            let pre_tilde = match next_math.as_ref() {
                Some(m) => m.display.as_str(),
                None => pre_math,
            };
            let next_single_tilde = rich_markdown::normalize_single_tilde_strikethrough(pre_tilde);
            let next_display = match next_single_tilde.as_ref() {
                Some(t) => t.display.clone(),
                None => pre_tilde.to_string(),
            };
            let display_changed = next_display != entry.display_text();
            let force_reparse = was_streaming
                && !is_streaming
                && (may_contain_markdown_table(&next_display)
                    || math::may_contain_latex_math(&next_display)
                    || rich_markdown::may_contain_rich_markdown(&next_display));
            entry.raw_content = raw_content.to_string();
            entry.is_streaming = is_streaming;
            entry.user_markdown = None;
            entry.linkified = next_linkified;
            entry.footnote_normalized = next_footnote;
            entry.math_normalized = next_math;
            entry.single_tilde_normalized = next_single_tilde;
            entry
                .single_tilde_escapes
                .sync(entry.single_tilde_normalized.as_ref());
            if display_changed || force_reparse {
                entry.applied_highlight_sig.clear();
                entry.state.update(cx, |tv, cx| {
                    if force_reparse {
                        force_full_reparse_text_view(tv, &next_display, cx);
                    } else {
                        tv.set_text(&next_display, cx);
                    }
                });
            }
            return entry.state.clone();
        }

        let linkified =
            linkify_annotation_anchors_markdown(raw_content, item_id, effective_anchor_max);
        let footnote_normalized = if is_streaming {
            None
        } else {
            rich_markdown::normalize_unreferenced_footnotes(&linkified.display)
        };
        let pre_math = match footnote_normalized.as_ref() {
            Some(f) => f.display.as_str(),
            None => linkified.display.as_str(),
        };
        let math_normalized = math::normalize_latex_markdown(pre_math);
        let pre_tilde = match math_normalized.as_ref() {
            Some(m) => m.display.as_str(),
            None => pre_math,
        };
        let single_tilde_normalized =
            rich_markdown::normalize_single_tilde_strikethrough(pre_tilde);
        let initial_display = match single_tilde_normalized.as_ref() {
            Some(t) => t.display.clone(),
            None => pre_tilde.to_string(),
        };
        let single_tilde_escapes =
            SharedSingleTildeEscapeMap::from_normalized(single_tilde_normalized.as_ref());
        let state = cx.new(|cx| {
            TextViewState::markdown(&initial_display, cx)
                .selectable(true)
                .hit_testable(true)
        });
        self.entries.insert(
            item_id.to_string(),
            CachedMessageTextView {
                last_used: self.clock,
                state: state.clone(),
                raw_content: raw_content.to_string(),
                linkified,
                user_markdown: None,
                footnote_normalized,
                math_normalized,
                single_tilde_normalized,
                single_tilde_escapes,
                is_streaming,
                applied_highlight_sig: Vec::new(),
                cached_skill_ranges: None,
            },
        );
        if !self
            .transcript_index
            .borrow()
            .as_ref()
            .is_some_and(|idx| idx.item_index_by_id.contains_key(item_id))
        {
            self.has_unverified_entries = true;
        }
        state
    }

    /// Synchronizes persistent `RangeHighlight` overlays across all cached `TextViewState` entries
    /// for unsent draft annotations, submitted thread annotations, and an optional active search
    /// jump match highlight (`V3-11` / `V3-16`).
    #[allow(dead_code)]
    pub fn sync_range_highlights(
        &mut self,
        thread: &ThreadSummary,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        search_highlight: Option<(&str, Range<usize>)>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        let empty_skills = BTreeSet::new();
        self.sync_range_highlights_with_skills(
            thread,
            draft_annotations,
            focused_annotation_id,
            search_highlight,
            &empty_skills,
            theme,
            cx,
        );
    }

    /// Synchronizes persistent `RangeHighlight` overlays including low-priority in-place jade-cyan
    /// Skill highlights inside sent `UserMessage` Wish Slip bubbles (`WO-173`), layered beneath
    /// user annotations and search match highlights.
    ///
    /// Strictly bounded to O(`self.entries.len()` + `draft_annotations.len()`) on steady-state
    /// frames (`WO-183`): offscreen messages without a mounted `TextViewState` never run skill
    /// tokenization, highlight aggregation, or full-transcript scans.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_range_highlights_with_skills(
        &mut self,
        thread: &ThreadSummary,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        search_highlight: Option<(&str, Range<usize>)>,
        known_skill_names: &BTreeSet<String>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        self.sync_range_highlights_with_skills_and_find(
            thread,
            draft_annotations,
            focused_annotation_id,
            search_highlight,
            None,
            known_skill_names,
            theme,
            cx,
        );
    }

    /// Extends [`Self::sync_range_highlights_with_skills`] with O(visible) multi-match in-thread
    /// `Ctrl+F` amber highlights (`WO-184`):
    /// - Ordinary matches in a mounted visible message paint in soft amber (`kind = 6`);
    /// - The currently active match paints last in bright amber (`kind = 7`), strictly overriding
    ///   ordinary matches, annotations, and inline skill highlights;
    /// - Closing the find bar passes `find_highlights = None`, clearing all search highlights on
    ///   mounted views immediately without touching offscreen transcript entries.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_range_highlights_with_skills_and_find(
        &mut self,
        thread: &ThreadSummary,
        draft_annotations: &[DraftAnnotation],
        focused_annotation_id: Option<&str>,
        search_highlight: Option<(&str, Range<usize>)>,
        find_highlights: Option<&InThreadSearchHighlights<'_>>,
        known_skill_names: &BTreeSet<String>,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            return;
        }

        self.ensure_transcript_index(thread);

        // Collect desired source highlights strictly for mounted `self.entries` (<= TEXT_VIEW_CAPACITY).
        // Painted in insertion order so later entries override earlier ones:
        // kind: 4/5 = low-priority UserMessage inline Skill highlight (Dark/Light, WO-173),
        //       0 = submitted annotation, 1 = draft annotation, 2 = focused annotation jump,
        //       3 = full-text search jump (Ctrl+K),
        //       6 = in-thread Ctrl+F ordinary match (soft amber, WO-184),
        //       7 = in-thread Ctrl+F active match (bright amber, highest priority, WO-184).
        type PendingHighlight = (Range<usize>, u8, Hsla);
        let skill_bg = theme.inline_skill_token_colors().bg;
        let skill_kind: u8 = if theme.mode == workbench_core::theme::ThemeMode::Dark {
            4
        } else {
            5
        };
        let skill_names_sig = hash_skill_names(known_skill_names);

        // Reconcile LRU protection strictly from cached streaming IDs, active drafts,
        // focused submitted annotation target(s), active search jump, and active Ctrl+F hit
        // (all O(1) / O(drafts)).
        self.protected_items.clear();
        let mut draft_by_item: HashMap<&str, Vec<PendingHighlight>> = HashMap::new();
        for ann in draft_annotations {
            let is_focused = focused_annotation_id == Some(ann.id.as_str());
            let (kind, color) = if is_focused {
                (2, theme.annotation_focused_highlight())
            } else {
                (1, theme.annotation_draft_highlight())
            };
            for (tid, range) in ann.all_spans() {
                if range.start < range.end {
                    self.protected_items.insert(tid.to_owned());
                    if self.entries.contains_key(tid) {
                        draft_by_item
                            .entry(tid)
                            .or_default()
                            .push((range, kind, color));
                    }
                }
            }
        }
        if let Some((target_item_id, ref range)) = search_highlight
            && range.start < range.end
        {
            self.protected_items.insert(target_item_id.to_owned());
        }
        let active_find_match = find_highlights.and_then(|fh| {
            let active_idx = fh.active_index?;
            fh.all_matches
                .get(active_idx)
                .filter(|m| m.is_text_view_body && m.byte_range.start < m.byte_range.end)
        });
        if let Some(active_hit) = active_find_match {
            self.protected_items.insert(active_hit.item_id.clone());
        }

        let index_ref = self.transcript_index.borrow();
        let Some(index) = index_ref.as_ref() else {
            return;
        };
        for streaming_id in &index.streaming_item_ids {
            self.protected_items.insert(streaming_id.clone());
        }
        if let Some(focused_id) = focused_annotation_id
            && let Some(targets) = index.submitted_targets_by_ann_id.get(focused_id)
        {
            for tid in targets {
                self.protected_items.insert(tid.clone());
            }
        }

        let find_ordinary_bg = theme.find_match_highlight();
        let find_active_bg = theme.find_active_match_highlight();
        let mut desired: Vec<PendingHighlight> = Vec::new();
        let mut next_sig: Vec<(usize, usize, u8)> = Vec::new();

        for (item_id, entry) in &mut self.entries {
            if entry.is_streaming {
                if !entry.applied_highlight_sig.is_empty() {
                    entry.applied_highlight_sig.clear();
                    entry.state.update(cx, |tv, cx| tv.clear_range_highlights(cx));
                }
                continue;
            }

            desired.clear();

            // Layer 1 (lowest visual priority): inline skill highlights for mounted UserMessages only.
            if let Some(&raw_ix) = index.item_index_by_id.get(item_id.as_str())
                && let Some(TranscriptItem::UserMessage { content, .. }) =
                    thread.transcript.get(raw_ix)
            {
                let content_hash = hash_str_bytes(content);
                let reuse_cached = entry.cached_skill_ranges.as_ref().is_some_and(
                    |(cached_sig, cached_len, cached_hash, _)| {
                        *cached_sig == skill_names_sig
                            && *cached_len == content.len()
                            && *cached_hash == content_hash
                    },
                );
                if !reuse_cached {
                    let computed =
                        find_user_message_skill_highlight_ranges(content, known_skill_names);
                    entry.cached_skill_ranges =
                        Some((skill_names_sig, content.len(), content_hash, computed));
                }
                if let Some((_, _, _, ranges)) = entry.cached_skill_ranges.as_ref() {
                    for range in ranges {
                        if range.start < range.end {
                            desired.push((range.clone(), skill_kind, skill_bg));
                        }
                    }
                }
            }

            // Layer 2: submitted annotations indexed by target_item_id in O(1).
            if let Some(spans) = index.submitted_annotations_by_target.get(item_id.as_str()) {
                for span in spans {
                    if span.range.start < span.range.end {
                        let is_focused = focused_annotation_id == Some(span.annotation_id.as_str());
                        let (kind, color) = if is_focused {
                            (2, theme.annotation_focused_highlight())
                        } else {
                            (0, theme.annotation_submitted_highlight())
                        };
                        desired.push((span.range.clone(), kind, color));
                    }
                }
            }

            // Layer 3: unsent draft annotations targeting this mounted entry.
            if let Some(drafts) = draft_by_item.get(item_id.as_str()) {
                desired.extend(drafts.iter().cloned());
            }

            // Layer 4: active full-text search jump highlight (Ctrl+K / sidebar search).
            if let Some((target_item_id, ref range)) = search_highlight
                && target_item_id == item_id.as_str()
                && range.start < range.end
            {
                desired.push((range.clone(), 3, theme.search_match_highlight()));
            }

            // Layer 5: ordinary in-thread Ctrl+F matches in this mounted visible message (O(1) lookup).
            if let Some(fh) = find_highlights
                && let Some(match_indices) = fh.matches_by_item.get(item_id.as_str())
            {
                for &match_idx in match_indices {
                    if fh.active_index == Some(match_idx) {
                        continue;
                    }
                    if let Some(hit) = fh.all_matches.get(match_idx)
                        && hit.is_text_view_body
                        && hit.byte_range.start < hit.byte_range.end
                    {
                        desired.push((hit.byte_range.clone(), 6, find_ordinary_bg));
                    }
                }
            }

            // Layer 6 (highest visual priority): currently active in-thread Ctrl+F match.
            if let Some(active_hit) = active_find_match
                && active_hit.item_id == item_id.as_str()
            {
                desired.push((active_hit.byte_range.clone(), 7, find_active_bg));
            }

            next_sig.clear();
            next_sig.extend(desired.iter().map(|(r, k, _)| (r.start, r.end, *k)));

            if next_sig == entry.applied_highlight_sig {
                continue;
            }

            if next_sig.is_empty() {
                entry.applied_highlight_sig.clear();
                entry.state.update(cx, |tv, cx| tv.clear_range_highlights(cx));
                continue;
            }

            let linkified = &entry.linkified;
            let user_markdown = entry.user_markdown.as_ref();
            let footnote_normalized = entry.footnote_normalized.as_ref();
            let math_normalized = entry.math_normalized.as_ref();
            let single_tilde_normalized = entry.single_tilde_normalized.as_ref();
            let applied = entry.state.update(cx, |tv, cx| {
                let rendered = tv.rendered_text();
                let mut highlights = Vec::with_capacity(desired.len());
                for (raw_range, _kind, color) in &desired {
                    let base_range = match user_markdown {
                        Some(umd) => umd.raw_to_display_range(raw_range.clone()),
                        None => linkified.raw_to_display_range(raw_range.clone()),
                    };
                    let fn_range = match footnote_normalized {
                        Some(fmd) => fmd.raw_to_display_range(base_range),
                        None => base_range,
                    };
                    let math_range = match math_normalized {
                        Some(mmd) => mmd.raw_to_display_range(fn_range),
                        None => fn_range,
                    };
                    let display_range = match single_tilde_normalized {
                        Some(tmd) => tmd.raw_to_display_range(math_range),
                        None => math_range,
                    };
                    if let Some(rendered_range) = rendered.range_for_source(display_range) {
                        highlights.push(RangeHighlight::new(rendered_range, *color));
                    }
                }
                if highlights.is_empty() {
                    tv.clear_range_highlights(cx);
                    false
                } else {
                    tv.set_range_highlights(highlights, cx).is_ok()
                }
            });

            if applied {
                entry.applied_highlight_sig.clear();
                entry.applied_highlight_sig.extend_from_slice(&next_sig);
            } else {
                entry.applied_highlight_sig.clear();
            }
        }
    }

    /// Calls `TextViewState::reveal_range` on `item_id` for the given raw Markdown source range.
    pub fn reveal_source_range(
        &self,
        item_id: &str,
        raw_source_range: Range<usize>,
        cx: &mut App,
    ) -> bool {
        let Some(entry) = self.entries.get(item_id) else {
            return false;
        };
        let display_range = entry.raw_to_display_range(raw_source_range);
        entry.state.update(cx, |tv, cx| {
            let rendered = tv.rendered_text();
            if let Some(rendered_range) = rendered.range_for_source(display_range) {
                tv.reveal_range(rendered_range, cx).is_ok()
            } else if !rendered.is_empty() {
                tv.reveal_range(0..0, cx).is_ok()
            } else {
                false
            }
        })
    }

    /// Inspects the current window-level `TextSelection` across cached `TextViewState`s (and any
    /// nested selectable table/callout views) in document order and returns an
    /// [`AnnotatableSelection`] if and only if:
    /// - A non-empty selection exists and pointer dragging has settled on every participating view;
    /// - Every participating message is finalized (`!is_streaming`);
    /// - At least one participating message resolves to a valid raw Markdown source range (via
    ///   `selected_source_range()` or the `WO-167` Markdown-aware fallback matcher when `gpui-base`
    ///   reports `SourceRangeSelection::Unmapped` or `display_to_raw_range` collapses).
    pub fn inspect_annotatable_selection(
        &self,
        thread: &ThreadSummary,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnnotatableSelection> {
        if self.active_thread_id.as_deref() != Some(thread.id.as_str()) {
            return None;
        }
        if !TextSelection::has_selection(window, cx) {
            return None;
        }

        // Pull window-level selected text FIRST so `gpui-base`'s `copy_with` synchronously
        // re-projects the active gesture snapshot onto every participant's `InlineState.selection`
        // before we inspect `selected_source_range()` / `selected_text()` pre-paint (`WO-167`).
        let window_quote = TextSelection::selected_text(window, cx);

        // Iterate strictly over mounted `self.entries` (<= TEXT_VIEW_CAPACITY) sorted by document
        // index via the cached O(1) index so active text selection never scans offscreen turns (`WO-183`).
        self.ensure_transcript_index(thread);
        let mut ordered_entries: Vec<(usize, &str, &CachedMessageTextView, bool)> = {
            let index_ref = self.transcript_index.borrow();
            let Some(index) = index_ref.as_ref() else {
                return None;
            };
            self.entries
                .iter()
                .filter_map(|(item_id, entry)| {
                    let &raw_ix = index.item_index_by_id.get(item_id.as_str())?;
                    let is_streaming = match thread.transcript.get(raw_ix)? {
                        TranscriptItem::AssistantMessage { is_streaming, .. } => *is_streaming,
                        TranscriptItem::UserMessage { .. } => false,
                        _ => return None,
                    };
                    Some((raw_ix, item_id.as_str(), entry, is_streaming))
                })
                .collect()
        };
        ordered_entries.sort_unstable_by_key(|(raw_ix, _, _, _)| *raw_ix);

        let mut candidates: Vec<SelectionCandidate<'_>> = Vec::with_capacity(ordered_entries.len());
        for (_, item_id, entry, is_streaming) in ordered_entries {
            let tv = entry.state.read(cx);
            let primary_is_selecting = tv.is_selecting();
            let primary_display_range = tv.selected_source_range();
            let primary_selected_text = tv.selected_text();
            let primary_view_bounds = {
                let b = tv.bounds();
                (!b.is_empty()).then_some(b)
            };

            let mut nested_candidates = Vec::new();
            if let Some(nested_list) = self.nested_views.get(item_id) {
                for nested in nested_list {
                    let Some(entity) = nested.state.upgrade() else {
                        continue;
                    };
                    let ntv = entity.read(cx);
                    let nested_display_range = ntv.selected_source_range();
                    let nested_selected_text = ntv.selected_text();
                    let nested_caret_bounds = nested_display_range
                        .as_ref()
                        .and_then(|dr| {
                            ntv.bounds_for_source_offset(dr.end, CaretAffinity::Upstream)
                                .or_else(|| {
                                    ntv.bounds_for_source_offset(
                                        dr.start,
                                        CaretAffinity::Downstream,
                                    )
                                })
                        })
                        .or_else(|| {
                            let b = ntv.bounds();
                            (!b.is_empty()).then_some(b)
                        });
                    nested_candidates.push(NestedSelectionCandidate {
                        span: nested.span.clone(),
                        is_selecting: ntv.is_selecting(),
                        has_display_range: nested_display_range.is_some(),
                        selected_text: nested_selected_text,
                        caret_bounds: nested_caret_bounds,
                    });
                }
            }

            candidates.push(SelectionCandidate {
                item_id,
                is_streaming: is_streaming || entry.is_streaming,
                mapping: entry.source_mapping(),
                primary_is_selecting,
                primary_display_range,
                primary_selected_text,
                primary_view_bounds,
                nested: nested_candidates,
            });
        }

        let fallback_anchor = Some(window.mouse_position());
        assemble_annotatable_selection(
            &candidates,
            &window_quote,
            fallback_anchor,
            |item_id, effective_display_range| {
                let entry = self.entries.get(item_id)?;
                let tv = entry.state.read(cx);
                tv.bounds_for_source_offset(effective_display_range.end, CaretAffinity::Upstream)
                    .or_else(|| {
                        tv.bounds_for_source_offset(
                            effective_display_range.start,
                            CaretAffinity::Downstream,
                        )
                    })
            },
        )
    }
}

struct NestedSelectionCandidate {
    span: Option<Range<usize>>,
    is_selecting: bool,
    has_display_range: bool,
    selected_text: String,
    caret_bounds: Option<Bounds<Pixels>>,
}

struct SelectionCandidate<'a> {
    item_id: &'a str,
    is_streaming: bool,
    mapping: SelectionSourceMapping<'a>,
    primary_is_selecting: bool,
    primary_display_range: Option<Range<usize>>,
    primary_selected_text: String,
    primary_view_bounds: Option<Bounds<Pixels>>,
    nested: Vec<NestedSelectionCandidate>,
}

fn is_valid_utf8_range(text: &str, range: &Range<usize>) -> bool {
    range.start < range.end
        && range.end <= text.len()
        && text.is_char_boundary(range.start)
        && text.is_char_boundary(range.end)
}

#[derive(Debug, Clone, Copy)]
struct ProjectedCharSpan {
    plain_start: usize,
    raw_start: usize,
    raw_end: usize,
}

struct MarkdownPlainProjection {
    plain: String,
    spans: Vec<ProjectedCharSpan>,
}

impl MarkdownPlainProjection {
    fn push_raw_char(&mut self, ch: char, raw_start: usize, raw_end: usize) {
        let plain_start = self.plain.len();
        self.plain.push(ch);
        self.spans.push(ProjectedCharSpan {
            plain_start,
            raw_start,
            raw_end,
        });
    }

    fn push_raw_str(&mut self, s: &str, raw_base: usize) {
        for (rel, ch) in s.char_indices() {
            self.push_raw_char(ch, raw_base + rel, raw_base + rel + ch.len_utf8());
        }
    }

    fn raw_range_for_plain_span(
        &self,
        plain_start: usize,
        plain_end: usize,
    ) -> Option<Range<usize>> {
        if plain_start >= plain_end || self.spans.is_empty() {
            return None;
        }
        let first_idx = self
            .spans
            .partition_point(|entry| entry.plain_start < plain_start);
        let first = self.spans.get(first_idx)?;
        let end_idx = self
            .spans
            .partition_point(|entry| entry.plain_start < plain_end);
        let last = end_idx.checked_sub(1).and_then(|ix| self.spans.get(ix))?;
        (first.raw_start < last.raw_end).then_some(first.raw_start..last.raw_end)
    }
}

fn is_thematic_break_line(trimmed: &str) -> bool {
    let mut marker: Option<u8> = None;
    let mut count = 0usize;
    for b in trimmed.bytes() {
        match b {
            b' ' | b'\t' => {}
            b'-' | b'*' | b'_' => {
                if let Some(prev) = marker {
                    if prev != b {
                        return false;
                    }
                } else {
                    marker = Some(b);
                }
                count += 1;
            }
            _ => return false,
        }
    }
    count >= 3
}

fn is_gfm_table_delimiter_line(trimmed: &str) -> bool {
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    let mut has_dash = false;
    for b in trimmed.bytes() {
        match b {
            b'-' => has_dash = true,
            b'|' | b':' | b' ' | b'\t' => {}
            _ => return false,
        }
    }
    has_dash
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return None;
    }
    let rest = &line[leading..];
    let first = *rest.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    if first == b'`' && rest[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence(line: &str, fence_char: u8, min_len: usize) -> bool {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading > 3 {
        return false;
    }
    let rest = &line[leading..];
    let len = rest.bytes().take_while(|&b| b == fence_char).count();
    len >= min_len && rest[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn strip_markdown_line_prefix(markdown: &str, line_start: usize, line_end: usize) -> (usize, usize) {
    let bytes = markdown.as_bytes();
    let mut cur = line_start;
    let mut end = line_end;

    // Strip repeated blockquote `>` markers.
    loop {
        let mut p = cur;
        let mut spaces = 0usize;
        while p < end && bytes[p] == b' ' && spaces < 3 {
            p += 1;
            spaces += 1;
        }
        if p < end && bytes[p] == b'>' {
            p += 1;
            if p < end && (bytes[p] == b' ' || bytes[p] == b'\t') {
                p += 1;
            }
            cur = p;
        } else {
            break;
        }
    }

    // Strip ATX heading prefix (`#`..`######` followed by space/tab/EOL) and optional closing `#`s.
    {
        let mut p = cur;
        let mut spaces = 0usize;
        while p < end && bytes[p] == b' ' && spaces < 3 {
            p += 1;
            spaces += 1;
        }
        let hashes = bytes[p..end].iter().take_while(|&&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let after_hashes = p + hashes;
            if after_hashes == end
                || bytes[after_hashes] == b' '
                || bytes[after_hashes] == b'\t'
            {
                let mut content_start = after_hashes;
                while content_start < end
                    && (bytes[content_start] == b' ' || bytes[content_start] == b'\t')
                {
                    content_start += 1;
                }
                let mut trimmed_end = end;
                while trimmed_end > content_start
                    && (bytes[trimmed_end - 1] == b' ' || bytes[trimmed_end - 1] == b'\t')
                {
                    trimmed_end -= 1;
                }
                let mut hash_trim = trimmed_end;
                while hash_trim > content_start && bytes[hash_trim - 1] == b'#' {
                    hash_trim -= 1;
                }
                if hash_trim < trimmed_end
                    && (hash_trim == content_start
                        || bytes[hash_trim - 1] == b' '
                        || bytes[hash_trim - 1] == b'\t')
                {
                    while hash_trim > content_start
                        && (bytes[hash_trim - 1] == b' ' || bytes[hash_trim - 1] == b'\t')
                    {
                        hash_trim -= 1;
                    }
                    end = hash_trim;
                }
                return (content_start, end);
            }
        }
    }

    // Strip unordered (`- `, `* `, `+ `) or ordered (`1. `, `1) `) list markers + task checkbox.
    {
        let mut p = cur;
        let mut spaces = 0usize;
        while p < end && bytes[p] == b' ' && spaces < 3 {
            p += 1;
            spaces += 1;
        }
        let list_after = if p + 1 < end
            && matches!(bytes[p], b'-' | b'*' | b'+')
            && matches!(bytes[p + 1], b' ' | b'\t')
        {
            Some(p + 2)
        } else {
            let digits = bytes[p..end]
                .iter()
                .take_while(|&&b| b.is_ascii_digit())
                .count();
            if (1..=9).contains(&digits)
                && p + digits + 1 < end
                && matches!(bytes[p + digits], b'.' | b')')
                && matches!(bytes[p + digits + 1], b' ' | b'\t')
            {
                Some(p + digits + 2)
            } else {
                None
            }
        };
        if let Some(mut after_marker) = list_after {
            while after_marker < end
                && (bytes[after_marker] == b' ' || bytes[after_marker] == b'\t')
            {
                after_marker += 1;
            }
            if after_marker + 4 <= end
                && bytes[after_marker] == b'['
                && matches!(bytes[after_marker + 1], b' ' | b'x' | b'X')
                && bytes[after_marker + 2] == b']'
                && matches!(bytes[after_marker + 3], b' ' | b'\t')
            {
                after_marker += 4;
            }
            cur = after_marker;
        }
    }

    (cur, end)
}

fn find_unescaped_pipes(slice: &str, base: usize) -> Vec<usize> {
    let bytes = slice.as_bytes();
    let mut pipes = Vec::new();
    let mut i = 0usize;
    let mut in_code_ticks = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && in_code_ticks == 0 && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if in_code_ticks == 0 {
                in_code_ticks = ticks;
            } else if in_code_ticks == ticks {
                in_code_ticks = 0;
            }
            i += ticks;
            continue;
        }
        if bytes[i] == b'|' && in_code_ticks == 0 {
            pipes.push(base + i);
        }
        i += 1;
    }
    pipes
}

fn find_inline_code_close(bytes: &[u8], start: usize, end: usize, tick_len: usize) -> Option<usize> {
    let mut i = start;
    while i < end {
        if bytes[i] == b'`' {
            let run = bytes[i..end].iter().take_while(|&&b| b == b'`').count();
            if run == tick_len {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn find_markdown_link(markdown: &str, bracket_open: usize, end: usize) -> Option<(usize, usize)> {
    let bytes = markdown.as_bytes();
    let mut i = bracket_open + 1;
    let mut bracket_depth = 1usize;
    let mut code_ticks = 0usize;
    let mut label_end = None;

    while i < end {
        if code_ticks == 0 && bytes[i] == b'\\' && i + 1 < end {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..end].iter().take_while(|&&b| b == b'`').count();
            if code_ticks == 0 {
                code_ticks = run;
            } else if code_ticks == run {
                code_ticks = 0;
            }
            i += run;
            continue;
        }
        if code_ticks == 0 {
            if bytes[i] == b'[' {
                bracket_depth += 1;
            } else if bytes[i] == b']' {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    label_end = Some(i);
                    break;
                }
            }
        }
        i += 1;
    }

    let label_end = label_end?;
    let next = label_end + 1;
    if next >= end {
        return None;
    }
    if bytes[next] == b'(' {
        let mut p = next + 1;
        let mut paren_depth = 1usize;
        let mut in_angle = false;
        while p < end {
            if bytes[p] == b'\\' && p + 1 < end {
                p += 2;
                continue;
            }
            if bytes[p] == b'<' && !in_angle {
                in_angle = true;
            } else if bytes[p] == b'>' && in_angle {
                in_angle = false;
            } else if !in_angle {
                if bytes[p] == b'(' {
                    paren_depth += 1;
                } else if bytes[p] == b')' {
                    paren_depth -= 1;
                    if paren_depth == 0 {
                        return Some((label_end, p + 1));
                    }
                }
            }
            p += 1;
        }
        return None;
    }
    if bytes[next] == b'[' {
        let mut p = next + 1;
        while p < end {
            if bytes[p] == b'\\' && p + 1 < end {
                p += 2;
                continue;
            }
            if bytes[p] == b']' {
                return Some((label_end, p + 1));
            }
            p += 1;
        }
    }
    None
}

fn try_decode_inline_html_tag(markdown: &str, start: usize, end: usize) -> Option<(Option<char>, usize)> {
    let bytes = markdown.as_bytes();
    if start + 2 >= end || bytes[start] != b'<' {
        return None;
    }
    let second = bytes[start + 1];
    if second != b'/' && !second.is_ascii_alphabetic() {
        return None;
    }
    let rel_gt = markdown[start + 1..end].find('>')?;
    let close_gt = start + 1 + rel_gt;
    let inner = &markdown[start + 1..close_gt];
    if inner.contains('<') {
        return None;
    }
    let trimmed = inner.trim();
    let rest = trimmed.strip_prefix('/').unwrap_or(trimmed);
    let name_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if name_len == 0 {
        return None;
    }
    let name = &rest[..name_len];
    if name.eq_ignore_ascii_case("br") {
        let tail = rest[name_len..].trim();
        if tail.is_empty() || tail == "/" {
            return Some((Some('\n'), close_gt + 1));
        }
    }
    let known_inline_tag = matches!(
        name.to_ascii_lowercase().as_str(),
        "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "ins"
            | "var"
            | "code"
            | "kbd"
            | "samp"
            | "tt"
            | "a"
            | "s"
            | "del"
            | "strike"
            | "sup"
            | "sub"
            | "mark"
            | "span"
    );
    known_inline_tag.then_some((None, close_gt + 1))
}

fn try_decode_common_entity(markdown: &str, start: usize, end: usize) -> Option<(char, usize)> {
    let slice = &markdown[start..end];
    const ENTITIES: [(&str, char); 7] = [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&apos;", '\''),
        ("&nbsp;", ' '),
    ];
    for (pat, ch) in ENTITIES {
        if slice.starts_with(pat) {
            return Some((ch, start + pat.len()));
        }
    }
    None
}

fn project_inline_markdown(
    markdown: &str,
    start: usize,
    end: usize,
    out: &mut MarkdownPlainProjection,
) {
    let bytes = markdown.as_bytes();
    let mut i = start;
    while i < end {
        let b = bytes[i];
        // 1. CommonMark backslash escape of ASCII punctuation.
        if b == b'\\' && i + 1 < end && bytes[i + 1].is_ascii_punctuation() {
            out.push_raw_char(bytes[i + 1] as char, i, i + 2);
            i += 2;
            continue;
        }
        // 2. Inline code span (`...` / ``...``): preserve interior verbatim.
        if b == b'`' {
            let tick_len = bytes[i..end].iter().take_while(|&&c| c == b'`').count();
            if let Some(close_start) = find_inline_code_close(bytes, i + tick_len, end, tick_len) {
                let mut code_start = i + tick_len;
                let mut code_end = close_start;
                if code_end >= code_start + 2
                    && bytes[code_start] == b' '
                    && bytes[code_end - 1] == b' '
                    && bytes[code_start..code_end].iter().any(|&c| c != b' ')
                {
                    code_start += 1;
                    code_end -= 1;
                }
                out.push_raw_str(&markdown[code_start..code_end], code_start);
                i = close_start + tick_len;
                continue;
            }
            out.push_raw_str(&markdown[i..i + tick_len], i);
            i += tick_len;
            continue;
        }
        // 3. Inline link `[label](url)` / reference link `[label][ref]` / image `![alt](url)`.
        if b == b'[' || (b == b'!' && i + 1 < end && bytes[i + 1] == b'[') {
            let bracket_open = if b == b'!' { i + 1 } else { i };
            if let Some((label_end, link_end)) = find_markdown_link(markdown, bracket_open, end) {
                project_inline_markdown(markdown, bracket_open + 1, label_end, out);
                i = link_end;
                continue;
            }
        }
        // 4. Inline HTML formatting tags and `<br>` injected by user-message line-break mapping.
        if b == b'<'
            && let Some((replacement, next_i)) = try_decode_inline_html_tag(markdown, i, end)
        {
            if let Some(ch) = replacement {
                out.push_raw_char(ch, i, next_i);
            }
            i = next_i;
            continue;
        }
        // 5. Common HTML entities.
        if b == b'&'
            && let Some((ch, next_i)) = try_decode_common_entity(markdown, i, end)
        {
            out.push_raw_char(ch, i, next_i);
            i = next_i;
            continue;
        }
        // 6. Emphasis / strikethrough delimiters (`**`, `~~`, non-intraword `_`/`__`, non-spaced `*`).
        if matches!(b, b'*' | b'_' | b'~') {
            let run_len = bytes[i..end].iter().take_while(|&&c| c == b).count();
            let prev_byte = (i > start).then(|| bytes[i - 1]);
            let next_byte = (i + run_len < end).then(|| bytes[i + run_len]);
            let skip_delim = match b {
                b'~' => run_len == 2,
                b'_' => {
                    let intraword = prev_byte.is_some_and(|c| c.is_ascii_alphanumeric())
                        && next_byte.is_some_and(|c| c.is_ascii_alphanumeric());
                    !intraword && (run_len == 1 || run_len == 2)
                }
                b'*' => {
                    if (2..=3).contains(&run_len) {
                        true
                    } else if run_len == 1 {
                        let prev_ws = prev_byte.is_none_or(|c| c.is_ascii_whitespace());
                        let next_ws = next_byte.is_none_or(|c| c.is_ascii_whitespace());
                        !(prev_ws && next_ws)
                    } else {
                        false
                    }
                }
                _ => false,
            };
            if skip_delim {
                i += run_len;
                continue;
            }
        }

        let ch = markdown[i..end]
            .chars()
            .next()
            .expect("inline cursor must stay on a UTF-8 char boundary");
        let ch_len = ch.len_utf8();
        out.push_raw_char(ch, i, i + ch_len);
        i += ch_len;
    }
}

fn project_markdown_with_raw_spans(markdown: &str) -> MarkdownPlainProjection {
    let mut out = MarkdownPlainProjection {
        plain: String::with_capacity(markdown.len()),
        spans: Vec::with_capacity(markdown.len()),
    };
    let bytes = markdown.as_bytes();
    let mut line_start = 0usize;
    let mut in_fence: Option<(u8, usize)> = None;

    while line_start < bytes.len() {
        let nl_rel = markdown[line_start..].find('\n');
        let (raw_line_end, next_line_start) = match nl_rel {
            Some(rel) => (line_start + rel, line_start + rel + 1),
            None => (bytes.len(), bytes.len()),
        };
        let content_end = if raw_line_end > line_start && bytes[raw_line_end - 1] == b'\r' {
            raw_line_end - 1
        } else {
            raw_line_end
        };
        let line = &markdown[line_start..content_end];

        if let Some((fc, flen)) = in_fence {
            if is_closing_fence(line, fc, flen) {
                in_fence = None;
            } else {
                out.push_raw_str(line, line_start);
                if content_end < next_line_start {
                    out.push_raw_char('\n', content_end, next_line_start);
                }
            }
            line_start = next_line_start;
            continue;
        }

        if let Some(fence) = parse_opening_fence(line) {
            in_fence = Some(fence);
            line_start = next_line_start;
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !out.plain.is_empty() && !out.plain.ends_with('\n') && content_end < next_line_start
            {
                out.push_raw_char('\n', content_end, next_line_start);
            }
            line_start = next_line_start;
            continue;
        }

        if is_thematic_break_line(trimmed) || is_gfm_table_delimiter_line(trimmed) {
            line_start = next_line_start;
            continue;
        }

        let (cur, end) = strip_markdown_line_prefix(markdown, line_start, content_end);
        let body = &markdown[cur..end];
        let pipes = find_unescaped_pipes(body, cur);
        let is_table_row = pipes.len() >= 2
            || (pipes.len() == 1 && body.trim().starts_with('|'))
            || (pipes.len() == 1 && body.trim().ends_with('|'));

        if is_table_row {
            let mut seg_starts = Vec::with_capacity(pipes.len() + 1);
            let mut prev = cur;
            for &pipe_pos in &pipes {
                seg_starts.push((prev, pipe_pos, Some(pipe_pos)));
                prev = pipe_pos + 1;
            }
            seg_starts.push((prev, end, None));

            let mut emitted_cell = false;
            for (cell_raw_start, cell_raw_end, delim_pipe) in seg_starts {
                let mut cs = cell_raw_start;
                let mut ce = cell_raw_end;
                while cs < ce && matches!(bytes[cs], b' ' | b'\t') {
                    cs += 1;
                }
                while ce > cs && matches!(bytes[ce - 1], b' ' | b'\t') {
                    ce -= 1;
                }
                if cs >= ce {
                    continue;
                }
                if emitted_cell {
                    let sep_pos = delim_pipe.unwrap_or(cs.saturating_sub(1));
                    let sep_end = (sep_pos + 1).min(bytes.len());
                    if sep_pos < sep_end && markdown.is_char_boundary(sep_pos) && markdown.is_char_boundary(sep_end) {
                        out.push_raw_char(' ', sep_pos, sep_end);
                    }
                }
                project_inline_markdown(markdown, cs, ce, &mut out);
                emitted_cell = true;
            }
        } else {
            project_inline_markdown(markdown, cur, end, &mut out);
        }

        if content_end < next_line_start {
            out.push_raw_char('\n', content_end, next_line_start);
        }
        line_start = next_line_start;
    }

    out
}

fn match_collapsed_whitespace(proj: &MarkdownPlainProjection, needle: &str) -> Option<Range<usize>> {
    let mut norm_needle = String::with_capacity(needle.len());
    let mut prev_ws = true;
    for ch in needle.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                norm_needle.push(' ');
                prev_ws = true;
            }
        } else {
            norm_needle.push(ch);
            prev_ws = false;
        }
    }
    let norm_needle = norm_needle.trim();
    if norm_needle.is_empty() {
        return None;
    }

    let mut norm_plain = String::with_capacity(proj.plain.len());
    let mut norm_spans: Vec<ProjectedCharSpan> = Vec::with_capacity(proj.spans.len());
    let mut prev_plain_ws = true;
    for (ch, span) in proj.plain.chars().zip(&proj.spans) {
        if ch.is_whitespace() {
            if !prev_plain_ws {
                norm_spans.push(ProjectedCharSpan {
                    plain_start: norm_plain.len(),
                    raw_start: span.raw_start,
                    raw_end: span.raw_end,
                });
                norm_plain.push(' ');
                prev_plain_ws = true;
            }
        } else {
            norm_spans.push(ProjectedCharSpan {
                plain_start: norm_plain.len(),
                raw_start: span.raw_start,
                raw_end: span.raw_end,
            });
            norm_plain.push(ch);
            prev_plain_ws = false;
        }
    }

    let pos = norm_plain.find(norm_needle)?;
    let end = pos + norm_needle.len();
    let first_idx = norm_spans.partition_point(|e| e.plain_start < pos);
    let first = norm_spans.get(first_idx)?;
    let end_idx = norm_spans.partition_point(|e| e.plain_start < end);
    let last = end_idx.checked_sub(1).and_then(|ix| norm_spans.get(ix))?;
    (first.raw_start < last.raw_end).then_some(first.raw_start..last.raw_end)
}

fn match_without_whitespace(proj: &MarkdownPlainProjection, needle: &str) -> Option<Range<usize>> {
    let compact_needle: String = needle.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact_needle.is_empty() {
        return None;
    }
    let mut compact_plain = String::with_capacity(proj.plain.len());
    let mut compact_spans: Vec<ProjectedCharSpan> = Vec::with_capacity(proj.spans.len());
    for (ch, span) in proj.plain.chars().zip(&proj.spans) {
        if !ch.is_whitespace() {
            compact_spans.push(ProjectedCharSpan {
                plain_start: compact_plain.len(),
                raw_start: span.raw_start,
                raw_end: span.raw_end,
            });
            compact_plain.push(ch);
        }
    }
    let pos = compact_plain.find(&compact_needle)?;
    let end = pos + compact_needle.len();
    let first_idx = compact_spans.partition_point(|e| e.plain_start < pos);
    let first = compact_spans.get(first_idx)?;
    let end_idx = compact_spans.partition_point(|e| e.plain_start < end);
    let last = end_idx.checked_sub(1).and_then(|ix| compact_spans.get(ix))?;
    (first.raw_start < last.raw_end).then_some(first.raw_start..last.raw_end)
}

fn match_in_projection(
    markdown: &str,
    proj: &MarkdownPlainProjection,
    needle: &str,
) -> Option<Range<usize>> {
    if let Some(pos) = proj.plain.find(needle)
        && let Some(range) = proj.raw_range_for_plain_span(pos, pos + needle.len())
        && is_valid_utf8_range(markdown, &range)
    {
        return Some(range);
    }
    if let Some(range) = match_collapsed_whitespace(proj, needle)
        && is_valid_utf8_range(markdown, &range)
    {
        return Some(range);
    }
    if let Some(range) = match_without_whitespace(proj, needle)
        && is_valid_utf8_range(markdown, &range)
    {
        return Some(range);
    }
    None
}

/// Locates rendered plain-text `selected` back to its exact UTF-8 byte range inside raw `markdown`
/// even across links (`[label](file:///...)`), inline code, emphasis, headings, ordered/unordered
/// lists, GFM tables, and `<br>` line breaks (`WO-167`).
pub(crate) fn locate_selected_text_in_markdown(
    markdown: &str,
    selected: &str,
) -> Option<Range<usize>> {
    let needle = selected.trim();
    if needle.is_empty() || markdown.is_empty() {
        return None;
    }

    // Fast path: exact verbatim substring in raw Markdown.
    if let Some(pos) = markdown.find(needle) {
        let range = pos..pos + needle.len();
        if is_valid_utf8_range(markdown, &range) {
            return Some(range);
        }
    }

    let proj = project_markdown_with_raw_spans(markdown);
    if let Some(range) = match_in_projection(markdown, &proj, needle) {
        return Some(range);
    }

    // Anchor fallback for selections crossing opaque custom blocks (e.g. Mermaid/SVG/math) whose
    // middle text differs slightly from source: align the first and last non-empty lines.
    let lines: Vec<&str> = needle
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() >= 2 {
        let first_range = match_in_projection(markdown, &proj, lines[0])?;
        let tail_slice = &markdown[first_range.start..];
        let tail_proj = project_markdown_with_raw_spans(tail_slice);
        let last_rel = match_in_projection(tail_slice, &tail_proj, lines[lines.len() - 1])?;
        let combined = first_range.start..(first_range.start + last_rel.end);
        if is_valid_utf8_range(markdown, &combined) {
            return Some(combined);
        }
    }

    None
}

/// Resolves `(raw_range, effective_display_range)` for a participating cached message, using
/// `gpui-base`'s `selected_source_range()` when mapped and falling back cleanly to Markdown-aware
/// recovery when `gpui-base` returns `None` (`SourceRangeSelection::Unmapped`) or when
/// `display_to_raw_range` collapses (`WO-167`).
fn resolve_selection_ranges(
    mapping: &SelectionSourceMapping<'_>,
    display_range: Option<Range<usize>>,
    selected_piece: &str,
) -> Option<(Range<usize>, Range<usize>)> {
    if let Some(dr) = display_range {
        let raw_range = mapping.display_to_raw_range(dr.clone());
        if is_valid_utf8_range(mapping.raw_content, &raw_range) {
            return Some((raw_range, dr));
        }
    }

    let trimmed = selected_piece.trim();
    if trimmed.is_empty() || mapping.raw_content.is_empty() {
        return None;
    }

    let raw_range = locate_selected_text_in_markdown(mapping.raw_content, trimmed)
        .or_else(|| {
            let display = mapping.display_text();
            if display == mapping.raw_content {
                return None;
            }
            let disp_range = locate_selected_text_in_markdown(display, trimmed)?;
            let mapped = mapping.display_to_raw_range(disp_range);
            is_valid_utf8_range(mapping.raw_content, &mapped).then_some(mapped)
        })
        .unwrap_or(0..mapping.raw_content.len());

    if !is_valid_utf8_range(mapping.raw_content, &raw_range) {
        return None;
    }
    let effective_display_range = mapping.raw_to_display_range(raw_range.clone());
    Some((raw_range, effective_display_range))
}

fn resolve_nested_selection_range(
    mapping: &SelectionSourceMapping<'_>,
    nested_span: Option<&Range<usize>>,
    selected_piece: &str,
) -> Option<Range<usize>> {
    let trimmed = selected_piece.trim();
    if trimmed.is_empty() || mapping.raw_content.is_empty() {
        return None;
    }

    if let Some(span) = nested_span {
        let raw_span = mapping.display_to_raw_range(span.clone());
        if is_valid_utf8_range(mapping.raw_content, &raw_span) {
            if let Some(rel) =
                locate_selected_text_in_markdown(&mapping.raw_content[raw_span.clone()], trimmed)
            {
                let abs = (raw_span.start + rel.start)..(raw_span.start + rel.end);
                if is_valid_utf8_range(mapping.raw_content, &abs) {
                    return Some(abs);
                }
            }
            return Some(raw_span);
        }
    }

    locate_selected_text_in_markdown(mapping.raw_content, trimmed)
        .filter(|r| is_valid_utf8_range(mapping.raw_content, r))
        .or_else(|| Some(0..mapping.raw_content.len()))
}

fn assemble_annotatable_selection<F>(
    candidates: &[SelectionCandidate<'_>],
    window_quote: &str,
    fallback_anchor_point: Option<Point<Pixels>>,
    mut resolve_primary_caret: F,
) -> Option<AnnotatableSelection>
where
    F: FnMut(&str, &Range<usize>) -> Option<Bounds<Pixels>>,
{
    let mut selected_spans: Vec<(String, Range<usize>, Option<Bounds<Pixels>>)> = Vec::new();
    let mut fallback_quotes: Vec<String> = Vec::new();

    for cand in candidates {
        let primary_active =
            !cand.primary_selected_text.is_empty() || cand.primary_display_range.is_some();
        if primary_active && cand.primary_is_selecting {
            return None;
        }
        for nested in &cand.nested {
            let nested_active = !nested.selected_text.is_empty() || nested.has_display_range;
            if nested_active && nested.is_selecting {
                return None;
            }
        }

        let mut merged_range: Option<Range<usize>> = None;
        let mut merged_bounds: Option<Bounds<Pixels>> = None;
        let mut item_quotes: Vec<&str> = Vec::new();

        if !cand.primary_selected_text.trim().is_empty() {
            // Hard V3-11 rule: NEVER allow annotating a streaming (unfinished) reply.
            if cand.is_streaming {
                return None;
            }
            if let Some((raw_range, effective_display_range)) = resolve_selection_ranges(
                &cand.mapping,
                cand.primary_display_range.clone(),
                &cand.primary_selected_text,
            ) {
                merged_bounds = resolve_primary_caret(cand.item_id, &effective_display_range)
                    .or(cand.primary_view_bounds);
                merged_range = Some(raw_range);
                item_quotes.push(cand.primary_selected_text.as_str());
            }
        }

        for nested in &cand.nested {
            if nested.selected_text.trim().is_empty() {
                continue;
            }
            if cand.is_streaming {
                return None;
            }
            if let Some(nested_raw_range) = resolve_nested_selection_range(
                &cand.mapping,
                nested.span.as_ref(),
                &nested.selected_text,
            ) {
                merged_range = Some(match merged_range {
                    Some(prev) => {
                        prev.start.min(nested_raw_range.start)..prev.end.max(nested_raw_range.end)
                    }
                    None => nested_raw_range,
                });
                if let Some(b) = nested.caret_bounds.or(cand.primary_view_bounds) {
                    merged_bounds = Some(b);
                }
                let piece = nested.selected_text.trim();
                if !item_quotes.iter().any(|existing| existing.contains(piece)) {
                    item_quotes.push(nested.selected_text.as_str());
                }
            }
        }

        if let Some(range) = merged_range {
            selected_spans.push((cand.item_id.to_string(), range, merged_bounds));
            for q in item_quotes {
                fallback_quotes.push(q.to_string());
            }
        }
    }

    if selected_spans.is_empty() {
        return None;
    }

    let quote = if !window_quote.trim().is_empty() {
        window_quote.trim().to_string()
    } else {
        fallback_quotes.join("\n").trim().to_string()
    };
    if quote.is_empty() {
        return None;
    }

    let anchor_point = selected_spans
        .iter()
        .rev()
        .find_map(|(_, _, b)| *b)
        .or_else(|| selected_spans.first().and_then(|(_, _, b)| *b))
        .map(|bounds| point(bounds.origin.x, bounds.origin.y))
        .or(fallback_anchor_point)?;

    let mut iter = selected_spans.into_iter();
    let (target_item_id, source_range, _) = iter.next()?;
    let extra_ranges = iter
        .map(|(tid, range, _)| AnnotationSourceSpan {
            target_item_id: tid,
            source_start: range.start,
            source_end: range.end,
        })
        .collect();

    Some(AnnotatableSelection {
        target_item_id,
        source_range,
        extra_ranges,
        quote,
        anchor_point,
    })
}

fn compact_inline_quote(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let short: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

/// Computes clamped `(x, y, max_w)` coordinates for the floating Selection Action Pill so it stays
/// fully inside the visible viewport whether anchored near the top bar or past the bottom edge of
/// a tall message (`WO-167`).
pub(crate) fn compute_selection_action_pill_position(
    anchor_x: f32,
    anchor_y: f32,
    viewport_width: f32,
    viewport_height: f32,
) -> (f32, f32, f32) {
    const PILL_H: f32 = 36.0;
    const PILL_MAX_W: f32 = 560.0;
    const MIN_Y: f32 = 56.0;
    let max_w = (viewport_width - 24.0).clamp(260.0, PILL_MAX_W);
    let x = anchor_x.clamp(12.0, (viewport_width - max_w - 12.0).max(12.0));
    let max_y = (viewport_height - PILL_H - 12.0).max(MIN_Y);
    let raw_y = anchor_y - PILL_H - 12.0;
    let y = if raw_y >= MIN_Y {
        raw_y.clamp(MIN_Y, max_y)
    } else {
        (anchor_y + 24.0).clamp(MIN_Y, max_y)
    };
    (x, y, max_w)
}

/// Renders the redesigned 4-action Selection Action Pill (`WO-120A`, `WO-176`):
/// - Left: single-line truncated excerpt preview (`“...”`)
/// - Right: compact quick actions:
///   1) **添加到会话** (`Q`) — inserts a pure excerpt quote reference directly into the composer
///   2) **批注** (`A`, amber accent) — opens the redesigned annotation popover
///   3) **固定事实** (`IconName::Pin`, local thread only) — pins the trimmed selection as a durable thread fact
///   4) **侧栏解释** (`B`, violet `#A78BFA` `/btw` accent) — appends to the isolated `/btw` queue
/// - Automatically flips below the selection when too close to the top bar (`raw_y < 56.0`) and
///   clamps against the bottom viewport edge (`WO-167`).
pub fn render_selection_action_pill(
    theme: &GpuiTheme,
    selection: &AnnotatableSelection,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const PILL_H: f32 = 36.0;
    let (x, y, max_w) = compute_selection_action_pill_position(
        f32::from(selection.anchor_point.x),
        f32::from(selection.anchor_point.y),
        viewport_width,
        viewport_height,
    );
    let quote_preview = compact_inline_quote(&selection.quote, 10);
    let can_pin_fact = !selection.quote.trim().is_empty()
        && cx
            .try_global::<crate::composer::ComposerContextFactsState>()
            .is_none_or(|st| {
                st.thread_id
                    .as_deref()
                    .is_some_and(|id| !id.trim().is_empty())
            });
    let sel_quote = selection.clone();
    let sel_ann = selection.clone();
    let sel_pin = selection.clone();
    let sel_btw = selection.clone();

    let amber = theme.annotation_amber();
    let amber_ink = theme.annotation_amber_ink();
    let amber_soft = theme.annotation_amber_soft();
    let brand = theme.brand;
    let brand_soft = theme.accent_soft;
    let aside = theme.aside_accent();
    let aside_soft = theme.aside_soft();
    let aside_border = theme.aside_border();

    let kbd_badge = |key_label: &'static str, theme: &GpuiTheme| {
        div()
            .h(px(17.))
            .px(px(4.))
            .rounded(px(4.))
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line_strong)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .child(
                div()
                    .font(theme.fonts.mono_font.clone())
                    .text_size(theme.fonts.meta())
                    .text_color(theme.text_faint)
                    .child(key_label),
            )
    };

    div()
        .id("floating-selection-action-pill")
        .absolute()
        .occlude()
        .left(px(x))
        .top(px(y))
        .h(px(PILL_H))
        .max_w(px(max_w))
        .px(px(4.))
        .rounded(px(11.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        // Prevent TextSelectionLayer from clearing the active selection on mouse-down.
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .when(!quote_preview.is_empty(), |pill| {
            pill.child(
                div()
                    .min_w(px(0.))
                    .max_w(px(96.))
                    .pl(px(7.))
                    .pr(px(5.))
                    .text_size(theme.fonts.caption())
                    .text_color(theme.text_faint)
                    .truncate()
                    .child(format!("“{quote_preview}”")),
            )
            .child(
                div()
                    .w(px(1.))
                    .h(px(16.))
                    .mx(px(2.))
                    .bg(theme.line_strong)
                    .flex_shrink_0(),
            )
        })
        // Action 1: Add pure quote reference directly to composer (Q)
        .child(
            div()
                .id("btn-selection-add-quote")
                .h(px(28.))
                .px(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover))
                .active(|s| s.bg(theme.active))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .flex_shrink_0()
                .tooltip(|window, cx| {
                    Tooltip::new("作为纯摘录引用加入输入框 (Q)").build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.add_selection_quote_to_composer(sel_quote.clone(), window, cx);
                }))
                .child(
                    svg()
                        .path(IconName::ArrowUpRight.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("添加到会话"),
                )
                .child(kbd_badge("Q", theme)),
        )
        // Action 2: Open annotation popover (A, amber emphasis)
        .child(
            div()
                .id("btn-selection-annotate")
                .h(px(28.))
                .px(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(move |s| s.bg(amber_soft).text_color(amber_ink))
                .active(|s| s.bg(theme.active))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .flex_shrink_0()
                .tooltip(|window, cx| Tooltip::new("写一条行内批注 (A)").build(window, cx))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.open_annotation_popover_from_selection(sel_ann.clone(), window, cx);
                }))
                .child(
                    svg()
                        .path(IconName::Pencil.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(amber),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("批注"),
                )
                .child(kbd_badge("A", theme)),
        )
        // Action 3: Pin trimmed selection excerpt directly as a durable thread fact (`WO-176`)
        .when(can_pin_fact, |pill| {
            pill.child(
                div()
                    .id("btn-selection-pin-fact")
                    .h(px(28.))
                    .px(px(7.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(brand_soft))
                    .active(|s| s.bg(theme.active))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.))
                    .flex_shrink_0()
                    .tooltip(|window, cx| {
                        Tooltip::new("将当前选中的精确摘录添加为本会话固定事实").build(window, cx)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.pin_selection_as_fact(sel_pin.clone(), window, cx);
                    }))
                    .child(
                        svg()
                            .path(IconName::Pin.path())
                            .size(px(13.))
                            .flex_shrink_0()
                            .text_color(brand),
                    )
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .whitespace_nowrap()
                            .child("固定事实"),
                    ),
            )
        })
        // Action 4: Collect into isolated `/btw` sidebar explain queue (B, violet accent)
        .child(
            div()
                .id("btn-selection-explain-btw")
                .h(px(28.))
                .px(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(move |s| s.bg(aside_soft))
                .active(|s| s.bg(theme.active))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .flex_shrink_0()
                .tooltip(|window, cx| {
                    Tooltip::new("收集到右侧栏 /btw 待解释队列，不会立即发送 (B)")
                        .build(window, cx)
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    GlobalState::suppress_text_selection(cx);
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.enqueue_selection_for_btw(sel_btw.clone(), window, cx);
                }))
                .child(
                    svg()
                        .path(IconName::Sparkles.path())
                        .size(px(13.))
                        .flex_shrink_0()
                        .text_color(aside),
                )
                .child(
                    div()
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child("侧栏解释"),
                )
                .child(
                    div()
                        .h(px(17.))
                        .px(px(4.))
                        .rounded(px(4.))
                        .bg(aside_soft)
                        .border_1()
                        .border_color(aside_border)
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(aside)
                                .child("/btw"),
                        ),
                )
                .child(kbd_badge("B", theme)),
        )
        .keep_text_selection("keep-floating-add-annotation-btn")
}

/// Compatibility alias forwarding to [`render_selection_action_pill`].
#[allow(dead_code)]
pub fn render_floating_annotate_button(
    theme: &GpuiTheme,
    selection: &AnnotatableSelection,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    render_selection_action_pill(theme, selection, viewport_width, viewport_height, cx)
}

/// Renders the redesigned floating annotation input popover (`WO-120A`):
/// - Header with amber `#N` index preview badge + title ("新批注" / "编辑批注") + close button
/// - Quoted excerpt strip with `2px` amber left border and soft amber tint (click to jump in edit mode)
/// - Focused input box supporting `Enter` / `Ctrl+Enter` to submit and `Esc` to cancel
/// - Footer with shortcut hint, cancel button, and amber primary submit button
pub fn render_annotation_popover(
    theme: &GpuiTheme,
    popover: &PendingAnnotationPopover,
    preview_index: usize,
    input: &Entity<InputState>,
    viewport_width: f32,
    viewport_height: f32,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    const POP_EST_H: f32 = 178.0;
    let pop_w = (viewport_width - 24.0).clamp(300.0, 384.0);
    let x = f32::from(popover.anchor_point.x)
        .clamp(12.0, (viewport_width - pop_w - 12.0).max(12.0));
    let below_y = f32::from(popover.anchor_point.y) + 14.0;
    let y = if below_y + POP_EST_H <= viewport_height - 12.0 {
        below_y.max(56.0)
    } else {
        (f32::from(popover.anchor_point.y) - POP_EST_H - 12.0)
            .clamp(56.0, (viewport_height - POP_EST_H - 12.0).max(56.0))
    };

    let quote_preview = compact_inline_quote(&popover.quote, 120);
    let quote_tooltip = compact_inline_quote(&popover.quote, 220);
    let editing_id = popover.editing_annotation_id.clone();
    let is_editing = editing_id.is_some();
    let can_confirm = !input.read(cx).value().trim().is_empty();
    let badge_num = preview_index.max(1);

    let amber = theme.annotation_amber();
    let amber_soft = theme.annotation_amber_soft();
    let amber_line = theme.annotation_amber_line();

    div()
        .id("floating-annotation-popover")
        .absolute()
        .occlude()
        .left(px(x))
        .top(px(y))
        .w(px(pop_w))
        .rounded(px(12.))
        .bg(theme.raised)
        .border_1()
        .border_color(theme.line_strong)
        .shadow(theme.sh_floating.clone())
        .overflow_hidden()
        .flex()
        .flex_col()
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            GlobalState::suppress_text_selection(cx);
            cx.stop_propagation();
        })
        .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| {
            this.cancel_annotation_popover(cx);
        }))
        // Popover header: amber #N preview badge + title + close X
        .child(
            div()
                .w_full()
                .px(px(12.))
                .py(px(8.))
                .border_b_1()
                .border_color(theme.line)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    div()
                        .h(px(18.))
                        .min_w(px(24.))
                        .px(px(5.))
                        .rounded(px(4.))
                        .bg(amber)
                        .flex()
                        .items_center()
                        .justify_center()
                        .flex_shrink_0()
                        .child(
                            div()
                                .font(theme.fonts.mono_font.clone())
                                .font_features(theme.tabular_nums())
                                .text_size(theme.fonts.meta())
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(gpui::Hsla::from(gpui::rgb(0x18181B)))
                                .child(format!("#{badge_num}")),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(theme.fonts.caption())
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(if is_editing { "编辑批注" } else { "新批注" }),
                )
                .child(
                    div()
                        .id("btn-close-annotation-popover")
                        .w(px(22.))
                        .h(px(22.))
                        .rounded(theme.r_chip)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover))
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.cancel_annotation_popover(cx);
                        }))
                        .child(
                            svg()
                                .path(IconName::X.path())
                                .size(px(12.))
                                .text_color(theme.text_faint),
                        ),
                ),
        )
        // Quoted excerpt strip with 2px amber left border
        .child({
            let tip = quote_tooltip.clone();
            let base_strip = div()
                .mx(px(12.))
                .mt(px(10.))
                .px(px(10.))
                .py(px(6.))
                .rounded_r(px(6.))
                .border_l_2()
                .border_color(amber)
                .bg(amber_soft);
            if let Some(edit_id) = editing_id {
                base_strip
                    .id("btn-inline-annotation-quote-jump")
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .tooltip(move |window, cx| {
                        Tooltip::new(format!("点击定位原文 · {tip}")).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.jump_to_draft_annotation_by_id(&edit_id, cx);
                    }))
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text_muted)
                            .line_clamp(2)
                            .child(quote_preview),
                    )
                    .into_any_element()
            } else {
                base_strip
                    .id("inline-annotation-quote-preview")
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(
                        div()
                            .text_size(theme.fonts.caption())
                            .text_color(theme.text_muted)
                            .line_clamp(2)
                            .child(quote_preview),
                    )
                    .into_any_element()
            }
        })
        // Input box inside a clean recessed frame
        .child(
            div()
                .mx(px(12.))
                .my(px(9.))
                .px(px(9.))
                .py(px(6.))
                .rounded(px(8.))
                .bg(theme.panel)
                .border_1()
                .border_color(amber_line)
                .text_size(px(theme.typo.ui_size))
                .text_color(theme.text)
                .child(
                    Input::new(input)
                        .appearance(false)
                        .bordered(false)
                        .text_size(px(theme.typo.ui_size)),
                ),
        )
        // Footer: shortcut hint + cancel + primary amber submit button
        .child(
            div()
                .w_full()
                .px(px(12.))
                .pb(px(10.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .font(theme.fonts.mono_font.clone())
                        .text_size(theme.fonts.meta())
                        .text_color(theme.text_faint)
                        .child("Ctrl+Enter / ↵ 挂入 · Esc 取消"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("btn-cancel-annotation-popover")
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(px(7.))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover))
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.cancel_annotation_popover(cx);
                                }))
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .text_color(theme.text_muted)
                                        .child("取消"),
                                ),
                        )
                        .child(
                            div()
                                .id("btn-confirm-annotation-popover")
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(7.))
                                .bg(if can_confirm { amber } else { theme.inset })
                                .border_1()
                                .border_color(if can_confirm { amber } else { theme.line })
                                .when(can_confirm, |btn| {
                                    btn.cursor_pointer()
                                        .hover(|s| s.bg(gpui::Hsla::from(gpui::rgb(0xFBBF24))))
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    if can_confirm {
                                        this.confirm_annotation_popover(window, cx);
                                    }
                                }))
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(if can_confirm {
                                            gpui::Hsla::from(gpui::rgb(0x1A1307))
                                        } else {
                                            theme.text_ghost
                                        })
                                        .child(if is_editing { "保存" } else { "挂入批注" }),
                                ),
                        ),
                ),
        )
        .keep_text_selection("keep-floating-annotation-popover")
}

/// Renders compact clickable amber `[#n]` back-reference badges under an assistant reply
/// whenever the reply actually cited matching annotation indices (`WO-120A`).
/// Hovering shows the corresponding annotation quote & note summary; clicking jumps back cleanly.
pub fn render_anchor_jump_pills(
    theme: &GpuiTheme,
    assistant_item_id: &str,
    referenced_indices: &[usize],
    annotations: &[DraftAnnotation],
    shell: gpui::WeakEntity<WorkbenchShell>,
) -> impl IntoElement {
    let amber_ink = theme.annotation_amber_ink();
    let amber_soft = theme.annotation_amber_soft();
    let amber_line = theme.annotation_amber_line();
    let amber_hover = theme.annotation_amber().opacity(0.22);

    div()
        .id(SharedString::from(format!(
            "anchor-pills-{assistant_item_id}"
        )))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(6.))
        .children(referenced_indices.iter().filter_map(|&num| {
            let ann = annotations.get(num.checked_sub(1)?)?;
            let quote_preview = ann.compact_quote(22);
            let note_preview = ann.compact_note(64);
            let tooltip_text = if quote_preview.is_empty() {
                format!("#{num} · {note_preview}")
            } else if note_preview.is_empty() {
                format!("#{num} · 「{quote_preview}」")
            } else {
                format!("#{num} · 「{}」\n{}", ann.compact_quote(56), note_preview)
            };
            let target_assistant_id = assistant_item_id.to_string();
            let shell = shell.clone();
            Some(
                div()
                    .id(SharedString::from(format!(
                        "btn-anchor-jump-{assistant_item_id}-{num}"
                    )))
                    .h(px(24.))
                    .px(px(7.))
                    .rounded(px(6.))
                    .bg(amber_soft)
                    .border_1()
                    .border_color(amber_line)
                    .cursor_pointer()
                    .hover(move |s| s.bg(amber_hover))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.))
                    .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        GlobalState::suppress_text_selection(cx);
                        cx.stop_propagation();
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = shell.update(cx, |this, cx| {
                            this.jump_to_message_annotation_anchor(&target_assistant_id, num, cx);
                        });
                    })
                    .child(
                        div()
                            .font(theme.fonts.mono_font.clone())
                            .font_features(theme.tabular_nums())
                            .text_size(theme.fonts.meta())
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(amber_ink)
                            .child(format!("#{num}")),
                    )
                    .when(!quote_preview.is_empty(), |pill| {
                        pill.child(
                            div()
                                .max_w(px(160.))
                                .text_size(theme.fonts.caption())
                                .text_color(theme.text_muted)
                                .truncate()
                                .child(quote_preview),
                        )
                    }),
            )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::FontConfig;
    use std::sync::{Arc, Mutex};
    use workbench_core::model::{HarnessKind, ThreadRunState, TurnMetrics};
    use workbench_core::theme::ThemeMode;

    #[test]
    fn wo039_stale_diff_survives_edit_roundtrip_and_requires_explicit_rebind() {
        let mut line = DiffAnchor {
            thread: "parent".into(),
            root: "D:/tree|2".into(),
            path: "src/文件%7C.rs".into(),
            base: "abc".into(),
            group: GitGroup::Staged,
            old: true,
            number: 409,
            original: "    old\n".into(),
            stale: false,
        };
        let mut ann = line.annotation("a".into(), "check".into());
        assert_eq!(DiffAnchor::decode(&ann), Some(line.clone()));
        line.mark_stale(&mut ann);
        ann.note = "edited".into();
        assert!(has_stale_annotations(std::slice::from_ref(&ann)));
        assert!(DiffAnchor::decode(&ann).unwrap().stale);
        line.original = "new".into();
        line.rebind(&mut ann);
        let updated = DiffAnchor::decode(&ann).unwrap();
        assert!(!updated.stale);
        assert_eq!(updated.original, "new");
        assert_eq!(ann.note, "edited");
        assert!(!has_stale_annotations(&[DraftAnnotation::new(
            "b",
            "msg",
            0..1,
            "x",
            "y"
        )]));
    }

    #[test]
    fn wo039_external_edit_then_rebind_or_remove() {
        use std::{fs, process::Command};
        let dir = std::env::temp_dir().join(format!(
            "wo039-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&dir)
                .status()
                .unwrap()
                .success()
        );
        let root = dir.to_str().unwrap();
        let file = dir.join("text.txt");
        fs::write(&file, "one\ntwo\n").unwrap();
        let mut anchor = DiffAnchor {
            thread: "parent".into(),
            root: root.into(),
            path: "text.txt".into(),
            base: git_base(root).unwrap(),
            group: GitGroup::Untracked,
            old: false,
            number: 2,
            original: "two".into(),
            stale: false,
        };
        let mut draft = vec![anchor.annotation("a".into(), "note".into())];
        assert!(!has_stale_annotations(&draft));
        fs::write(&file, "one\nchanged\n").unwrap();
        assert!(has_stale_annotations(&draft));
        anchor.mark_stale(&mut draft[0]);
        draft[0].note = "edited".into();
        fs::write(&file, "one\ntwo\n").unwrap();
        assert!(has_stale_annotations(&draft));
        anchor.current().unwrap().rebind(&mut draft[0]);
        assert!(!has_stale_annotations(&draft));
        fs::remove_file(&file).unwrap();
        assert!(has_stale_annotations(&draft));
        draft.clear();
        assert!(!has_stale_annotations(&draft));
        fs::remove_dir_all(dir).unwrap();
    }

    fn sample_thread(id: &str, items: Vec<TranscriptItem>) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            workspace_id: "ws-1".into(),
            title: format!("Thread {id}"),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Completed,
            updated_label: "刚刚".into(),
            updated_at_ms: 1000,
            turn_metrics: TurnMetrics::empty(),
            pending_interactions: Vec::new(),
            transcript: items,
            archived_history_pages: Vec::new(),
            total_transcript_items: 2,
            earliest_loaded_seq: Some(1),
            latest_loaded_seq: None,
            has_older_history: false,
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
    fn v3_11_text_view_cache_reuses_entity_on_stream_push_str_and_evicts_all_on_thread_switch() {
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let theme = GpuiTheme::new(ThemeMode::Light, FontConfig::detect(cx));
            let mut cache = TranscriptTextViewCache::default();

            // 1. Streaming assistant message: create once and append incrementally via `push_str`.
            let tv_stream = cache.ensure_message("thr-a", "msg-a-1", "第一段正文", true, 0, cx);
            let initial_entity_id = tv_stream.entity_id();

            assert!(cache.push_stream_delta("msg-a-1", "\n\n```rust\nfn main() {}\n```", cx));
            let tv_after_delta = cache.ensure_message(
                "thr-a",
                "msg-a-1",
                "第一段正文\n\n```rust\nfn main() {}\n```\n\n- 列表项一",
                true,
                0,
                cx,
            );
            assert_eq!(
                tv_after_delta.entity_id(),
                initial_entity_id,
                "streaming append must reuse the same Entity<TextViewState> via push_str"
            );

            // 2. Finalize message + add an assistant reply with `[#1]` anchor and a Pi weak-model reply without anchors.
            let final_md = "第一段正文\n\n```rust\nfn main() {}\n```\n\n- 列表项一";
            let _ = cache.ensure_message("thr-a", "msg-a-1", final_md, false, 0, cx);
            let _ = cache.ensure_message(
                "thr-a",
                "msg-a-2",
                "针对 [#1] 建议补充边界测试。",
                false,
                1,
                cx,
            );
            let _ = cache.ensure_message(
                "thr-a",
                "msg-pi-weak",
                "普通 Markdown 回复，未包含编号锚点。",
                false,
                1,
                cx,
            );
            assert_eq!(cache.len(), 3);
            assert_eq!(
                cache
                    .get("msg-a-2")
                    .expect("cached anchored reply")
                    .linkified
                    .referenced_indices,
                vec![1]
            );
            assert!(
                cache
                    .get("msg-pi-weak")
                    .expect("cached weak reply")
                    .linkified
                    .referenced_indices
                    .is_empty(),
                "weak-model reply without anchors must degrade cleanly with zero edits"
            );

            // 3. Persistent range highlight + reveal_range on finalized message.
            let ann = DraftAnnotation::new(
                "ann-ui-1",
                "msg-a-1",
                0.."第一段正文".len(),
                "第一段正文",
                "请补充说明",
            );
            let thread_a = sample_thread(
                "thr-a",
                vec![
                    TranscriptItem::assistant("msg-a-1", final_md, "10:00", false),
                    TranscriptItem::assistant("msg-a-2", "针对 [#1] 建议补充边界测试。", "10:01", false),
                ],
            );
            cache.sync_range_highlights(
                &thread_a,
                std::slice::from_ref(&ann),
                Some("ann-ui-1"),
                None,
                &theme,
                cx,
            );
            assert_eq!(
                cache
                    .get("msg-a-1")
                    .expect("cached msg-a-1")
                    .applied_highlight_sig
                    .len(),
                1
            );
            assert!(cache.reveal_source_range("msg-a-1", ann.primary_range(), cx));

            // 4. Thread switch MUST synchronously evict every cached `Entity<TextViewState>`.
            let evicted = cache.evict_for_thread_switch(Some("thr-b".into()));
            assert_eq!(evicted, 3);
            assert!(cache.is_empty());
            assert_eq!(cache.len(), 0);

            // 5. V3-17 right-panel `syntect` highlighter, Artifact annotation reuse, and preview cache eviction.
            crate::right_panel::files::verify_v3_17_headless_preview_and_cache_eviction(cx);

            // 6. V3-11 `ElementExt::keep_text_selection` compiles & attaches cleanly onto GPUI containers
            //    without panicking in headless context.
            use gpui_base::ElementExt as _;
            let _keep_btn = div()
                .id("probe-keep-btn")
                .child("添加批注")
                .keep_text_selection("keep-floating-add-annotation-btn");
            let _keep_pop = div()
                .id("probe-keep-popover")
                .child("批注框")
                .keep_text_selection("keep-floating-annotation-popover");

            // 7. WO-013: UserMessage line-break preservation, blank lines, CRLF, fenced code blocks,
            //    plain copy without trailing spaces, and annotation highlight/reveal alignment.
            verify_wo_013_user_message_linebreaks_headless(&theme, cx);

            // 8. WO-015: Long Markdown table streaming across fragmented chunks + finalization.
            verify_wo_015_markdown_table_streaming_headless(cx);
            verify_wo147_text_view_lru(&theme, cx);

            // 9. WO-013: Inline table rendering style + TableLightbox headless lifecycle.
            crate::thread::table::verify_wo_013_table_parsing_and_lightbox_headless(&theme, cx);

            // 10. WO-163: Rich Markdown footnotes + DiagramLightbox headless lifecycle.
            crate::thread::rich_markdown::verify_wo163_rich_markdown_headless(cx);

            // 11. WO-167: Real 4.1 KiB repro message caching, nested table view registration, and
            //     `Unmapped`/selected-text LRU protection in headless GPUI.
            verify_wo167_repro_message_headless(cx);

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(*verified.lock().unwrap(), "headless GPUI verification must execute");
    }

    fn verify_wo167_repro_message_headless(cx: &mut App) {
        let mut cache = TranscriptTextViewCache::default();
        let tv = cache.ensure_message("thr-wo167", "msg-repro", WO167_REPRO_MESSAGE, false, 0, cx);
        let nested_table_tv = cx.new(|cx| {
            TextViewState::markdown(
                "| 核对项 | 一致性 |\n| --- | --- |\n| **4. 展示上限** | **❌ 不一致（真实缺陷）** |",
                cx,
            )
            .selectable(true)
            .hit_testable(true)
        });
        let table_start = WO167_REPRO_MESSAGE
            .find("| 核对项 |")
            .expect("table start in repro message");
        let table_end = WO167_REPRO_MESSAGE
            .find("\n\n---")
            .expect("table end in repro message");
        cache.register_nested_text_view(
            "msg-repro",
            Some(table_start..table_end),
            nested_table_tv.downgrade(),
        );
        // Deduplication on repeat registration must keep a single nested entry.
        cache.register_nested_text_view(
            "msg-repro",
            Some(table_start..table_end),
            nested_table_tv.downgrade(),
        );
        assert_eq!(
            cache
                .nested_views
                .get("msg-repro")
                .map(Vec::len)
                .unwrap_or(0),
            1
        );

        // Protect parent entry when nested table view has an active selection during LRU trim.
        nested_table_tv.update(cx, |nv, cx| nv.select_all(cx));
        for i in 0..TEXT_VIEW_CAPACITY * 2 {
            cache.ensure_user_message("thr-wo167", &format!("fill-{i}"), "filler", cx);
        }
        assert!(
            cache.get("msg-repro").is_some(),
            "parent message must stay pinned in LRU while its nested table TextView has a selection"
        );
        assert_eq!(
            cache.get("msg-repro").unwrap().state.entity_id(),
            tv.entity_id()
        );

        // Thread switch clears both primary and nested caches cleanly.
        cache.evict_for_thread_switch(Some("thr-other".into()));
        assert!(cache.is_empty());
        assert!(cache.nested_views.is_empty());
    }

    fn verify_wo147_text_view_lru(theme: &GpuiTheme, cx: &mut App) {
        let mut cache = TranscriptTextViewCache::default();
        let selected = cache.ensure_user_message("t", "selected", "keep", cx);
        selected.update(cx, |tv, cx| tv.select_all(cx));
        cache.ensure_message("t", "stream", "partial", true, 0, cx);
        cache.ensure_message("t", "draft", "note", false, 0, cx);
        let ann = DraftAnnotation::new("a", "draft", 0..4, "note", "comment");
        cache.sync_range_highlights(
            &sample_thread(
                "t",
                vec![TranscriptItem::assistant("stream", "partial", "", true)],
            ),
            &[ann],
            None,
            None,
            theme,
            cx,
        );
        for i in 0..TEXT_VIEW_CAPACITY * 3 {
            cache.ensure_user_message("t", &format!("m{i}"), "content", cx);
            cache.ensure_user_message("t", "hot", "often", cx);
        }
        assert_eq!(cache.len(), TEXT_VIEW_CAPACITY);
        assert!(cache.get("m0").is_none());
        assert!(cache.get("hot").is_some());
        assert!(cache.get("stream").is_some());
        assert!(cache.get("draft").is_some());
        assert_eq!(
            cache.get("selected").unwrap().state.entity_id(),
            selected.entity_id()
        );
        assert!(cache.push_stream_delta("stream", " tail", cx));
        assert_eq!(cache.get("stream").unwrap().raw_content, "partial tail");
        let reloaded = cache.ensure_user_message("t", "m0", "content", cx);
        assert_eq!(
            cache.get("m0").unwrap().state.entity_id(),
            reloaded.entity_id()
        );
    }

    fn verify_wo_013_user_message_linebreaks_headless(theme: &GpuiTheme, cx: &mut App) {
        let mut cache = TranscriptTextViewCache::default();

        // Single newline (exact bug repro: Latin -> CJK soft break must NOT collapse into space).
        let raw_single = "feat\n需要在设置中支持每个harness设置默认模型";
        let tv_single = cache.ensure_user_message("thr-wo013", "user-1", raw_single, cx);
        let rendered_single = tv_single.read(cx).rendered_text();
        assert_eq!(
            rendered_single.as_str(),
            "feat\n需要在设置中支持每个harness设置默认模型\n",
            "single newline in UserMessage must render as a real line break without trailing spaces"
        );
        // Generic `ensure_message` (used by jump/search helpers) must NOT clobber cached UserMessage formatting.
        let tv_after_generic =
            cache.ensure_message("thr-wo013", "user-1", raw_single, false, 0, cx);
        assert_eq!(tv_after_generic.entity_id(), tv_single.entity_id());
        assert_eq!(
            tv_after_generic.read(cx).rendered_text().as_str(),
            "feat\n需要在设置中支持每个harness设置默认模型\n"
        );

        // CJK-to-CJK single newline must NOT be joined with zero space by gpui-base's join_soft_breaks.
        let raw_cjk = "第一行中文\n第二行中文\n第三行中文";
        let tv_cjk = cache.ensure_user_message("thr-wo013", "user-cjk", raw_cjk, cx);
        assert_eq!(
            tv_cjk.read(cx).rendered_text().as_str(),
            "第一行中文\n第二行中文\n第三行中文\n"
        );

        // Single & multiple blank lines must preserve exact newline counts without `&nbsp;` or spaces.
        let raw_blanks = "第一段\n\n第二段\n\n\n第三段";
        let tv_blanks = cache.ensure_user_message("thr-wo013", "user-blanks", raw_blanks, cx);
        assert_eq!(
            tv_blanks.read(cx).rendered_text().as_str(),
            "第一段\n\n第二段\n\n\n第三段\n"
        );

        // CRLF normalization must not leave `\r` or collapse line breaks.
        let raw_crlf = "feat\r\n第二行\r\n\r\n第三行";
        let tv_crlf = cache.ensure_user_message("thr-wo013", "user-crlf", raw_crlf, cx);
        assert_eq!(
            tv_crlf.read(cx).rendered_text().as_str(),
            "feat\n第二行\n\n第三行\n"
        );

        // Fenced code blocks must keep internal line breaks verbatim without extra trailing spaces.
        let raw_code = "说明\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n结束";
        let tv_code = cache.ensure_user_message("thr-wo013", "user-code", raw_code, cx);
        assert_eq!(
            tv_code.read(cx).rendered_text().as_str(),
            "说明\nfn main() {\n    println!(\"hi\");\n}\n结束\n"
        );

        // Annotation range highlight + reveal on a multi-line UserMessage (mapping raw -> display).
        let target_phrase = "第三行";
        let phrase_start = raw_crlf.find(target_phrase).expect("phrase present");
        let phrase_range = phrase_start..phrase_start + target_phrase.len();
        let ann = DraftAnnotation::new(
            "ann-user-wo013",
            "user-crlf",
            phrase_range.clone(),
            target_phrase,
            "检查第三行",
        );
        let thread = sample_thread(
            "thr-wo013",
            vec![TranscriptItem::user("user-crlf", raw_crlf, "10:00")],
        );
        cache.sync_range_highlights(
            &thread,
            std::slice::from_ref(&ann),
            Some("ann-user-wo013"),
            None,
            theme,
            cx,
        );
        assert_eq!(
            cache
                .get("user-crlf")
                .expect("cached user-crlf")
                .applied_highlight_sig
                .len(),
            1,
            "highlight on line after CRLF and blank line must map and apply cleanly"
        );
        assert!(cache.reveal_source_range("user-crlf", phrase_range, cx));

        // Select-all plain copy must produce exact clean lines with zero injected trailing spaces or `<br>`.
        tv_single.update(cx, |tv, cx| tv.select_all(cx));
        assert_eq!(
            tv_single.read(cx).selected_text(),
            "feat\n需要在设置中支持每个harness设置默认模型\n"
        );
        tv_blanks.update(cx, |tv, cx| tv.select_all(cx));
        assert_eq!(
            tv_blanks.read(cx).selected_text(),
            "第一段\n\n第二段\n\n\n第三段\n"
        );
    }

    fn verify_wo_015_markdown_table_streaming_headless(cx: &mut App) {
        let mut cache = TranscriptTextViewCache::default();

        // 1. Repro Figure 1: long 14-row GFM table (WO-001..WO-014) streamed across awkward
        //    mid-row chunk boundaries (including mid-row 4 `WO-004` split) and finalized with
        //    identical display text (`display_changed == false`).
        let chunks = [
            "已完成工单总览如下：\n\n| 工单 | 核心改动 | 审查 | 状态 |\n",
            "| --- | --- | --- |",
            " --- |\n| WO-001 | 默认模型配置 | R-1 approve | 已合并 |\n",
            "| WO-002 | 窗口最小尺寸约束 | R-1 approve | 已合并 |\n| WO-003 | 工具执行摘要折叠 | R-1 approve | 已合并 |\n",
            "| WO-004 | 将每个工具拆分",
            "为独立卡片 | R-2 approve | 已合并 |\n",
            "| WO-005 | 流式日志虚拟化 | R-1 approve | 已合并 |\n| WO-006 | 搜索高亮定位 | R-1 approve | 已合并 |\n",
            "| WO-007 | 侧栏项目排序 | R-1 approve | 已合并 |\n| WO-008 | 终端输出复制 | R-1 approve | 已合并 |\n",
            "| WO-009 | 会话恢复兜底 | R-1 approve | 已合并 |\n| WO-010 | 右栏预览缓存 | R-1 approve | 已合并 |\n",
            "| WO-011 | 主题切换平滑过渡 | R-1 approve | 已合并 |\n| WO-012 | 默认思考档位继承 | R-1 approve | 已合并 |\n",
            "| WO-013 | 用户消息保留换行 | R-1 approve | 已合并 |\n",
            "| WO-014 | 任务运行中会话排队模式 | R-1 approve | 已合并 |",
        ];
        let full_table_md: String = chunks.concat();
        assert!(
            full_table_md.len() <= TEXT_VIEW_SYNC_REPLACE_LIMIT,
            "repro table fixture should exercise synchronous full reparse"
        );

        let reference_tv = cx.new(|cx| TextViewState::markdown(&full_table_md, cx));
        let expected_rendered = reference_tv.read(cx).rendered_text().as_str().to_string();
        assert!(
            !expected_rendered.contains('|'),
            "reference parsed GFM table must not leak raw pipe delimiters into rendered text"
        );
        assert!(expected_rendered.contains("WO-004"));
        assert!(expected_rendered.contains("将每个工具拆分为独立卡片"));
        assert!(expected_rendered.contains("WO-014"));

        // Start streaming with chunk 0.
        let mut accumulated = chunks[0].to_string();
        let tv = cache.ensure_message("thr-wo015", "msg-table", &accumulated, true, 0, cx);
        let initial_entity_id = tv.entity_id();

        // Stream chunks 1..=9 via `push_stream_delta`.
        for chunk in &chunks[1..=9] {
            accumulated.push_str(chunk);
            assert!(cache.push_stream_delta("msg-table", chunk, cx));
        }

        // Mid-stream check right after row 4..12 newline deltas: row 4 must already be intact in
        // the parsed table with zero raw `|` delimiters leaked as plain paragraph text.
        let mid_rendered = tv.read(cx).rendered_text().as_str().to_string();
        assert!(
            !mid_rendered.contains('|'),
            "mid-stream table refresh must prevent row 4..12 from fracturing into raw pipe text: {mid_rendered:?}"
        );
        assert!(mid_rendered.contains("WO-004"));
        assert!(mid_rendered.contains("将每个工具拆分为独立卡片"));
        assert!(mid_rendered.contains("WO-012"));

        // Feed chunk 10 (contains `\n`) through `ensure_message`'s streaming append branch.
        accumulated.push_str(chunks[10]);
        let tv_streaming =
            cache.ensure_message("thr-wo015", "msg-table", &accumulated, true, 0, cx);
        assert_eq!(
            tv_streaming.entity_id(),
            initial_entity_id,
            "streaming table refresh must reuse the cached Entity<TextViewState>"
        );
        assert!(
            tv_streaming
                .read(cx)
                .rendered_text()
                .as_str()
                .contains("WO-013"),
            "ensure_message streaming newline branch must refresh GFM table synchronously"
        );

        // Feed final row `WO-014` without trailing newline (keeps `push_str` path during streaming).
        accumulated.push_str(chunks[11]);
        assert!(cache.push_stream_delta("msg-table", chunks[11], cx));
        assert_eq!(accumulated, full_table_md);

        // Finalize (`is_streaming: true -> false`) with identical display text (`display_changed == false`):
        // must still force an authoritative full reparse so the final row `WO-014` and full table
        // match the fresh reference parse byte-for-byte.
        let tv_final =
            cache.ensure_message("thr-wo015", "msg-table", &full_table_md, false, 0, cx);
        assert_eq!(
            tv_final.entity_id(),
            initial_entity_id,
            "finalizing streamed table must reuse the same Entity<TextViewState>"
        );
        assert_eq!(
            tv_final.read(cx).rendered_text().as_str(),
            expected_rendered.as_str(),
            "finalized streamed table must match fresh full parse without truncated rows or raw pipes"
        );
        let wo014_start = full_table_md.find("WO-014").expect("WO-014 present");
        assert!(
            cache.reveal_source_range("msg-table", wo014_start..wo014_start + "WO-014".len(), cx),
            "source range on the last streamed table row must resolve cleanly after finalization"
        );

        // 2. Pipe-less-edge GFM table where a chunk lands right after `\n` before the row's first `|`
        //    (temporarily closing the table into a trailing Paragraph during streaming), then completes.
        let no_outer_chunks = [
            "工单 | 说明 | 状态\n--- | --- | ---\nWO-001 | 初始化 | 已合并\nWO-002 | 样式 | 已合并\n",
            "WO-003 | 折叠 | 已合并\nWO-004",
            " | 拆分为独立卡片 | 已合并\nWO-005 | 流式修复 | 已合并",
        ];
        let full_no_outer: String = no_outer_chunks.concat();
        let ref_no_outer = cx.new(|cx| TextViewState::markdown(&full_no_outer, cx));
        let expected_no_outer = ref_no_outer.read(cx).rendered_text().as_str().to_string();
        assert!(!expected_no_outer.contains('|'));

        let tv_no_outer = cache.ensure_message(
            "thr-wo015",
            "msg-table-no-outer",
            no_outer_chunks[0],
            true,
            0,
            cx,
        );
        assert!(cache.push_stream_delta("msg-table-no-outer", no_outer_chunks[1], cx));
        assert!(cache.push_stream_delta("msg-table-no-outer", no_outer_chunks[2], cx));
        let tv_no_outer_final = cache.ensure_message(
            "thr-wo015",
            "msg-table-no-outer",
            &full_no_outer,
            false,
            0,
            cx,
        );
        assert_eq!(tv_no_outer_final.entity_id(), tv_no_outer.entity_id());
        assert_eq!(
            tv_no_outer_final.read(cx).rendered_text().as_str(),
            expected_no_outer.as_str(),
            "table split mid-row before first pipe must recover completely on newline refresh & finalization"
        );

        // 3. Large (`> 4 KiB`) table message must pivot via the non-blanking sentinel branch without
        //    clearing the already-rendered document while async replacement runs.
        let small_prefix = "| 编号 | 描述 |\n| --- | --- |\n| R-001 | 初始行 |\n";
        let tv_large = cache.ensure_message("thr-wo015", "msg-table-large", small_prefix, true, 0, cx);
        let before_large = tv_large.read(cx).rendered_text().as_str().to_string();
        assert!(before_large.contains("初始行"));
        let mut large_delta = String::new();
        for i in 2..=120 {
            large_delta.push_str(&format!(
                "| R-{i:03} | 这是一段用于超过四千字节同步替换阈值的长表格单元格内容 |\n"
            ));
        }
        let full_large = format!("{small_prefix}{large_delta}");
        assert!(full_large.len() > TEXT_VIEW_SYNC_REPLACE_LIMIT);
        assert!(cache.push_stream_delta("msg-table-large", &large_delta, cx));
        assert!(
            !tv_large.read(cx).rendered_text().as_str().is_empty(),
            "forcing full reparse above 4 KiB must not synchronously blank the currently painted document"
        );
        let tv_large_final =
            cache.ensure_message("thr-wo015", "msg-table-large", &full_large, false, 0, cx);
        assert_eq!(tv_large_final.entity_id(), tv_large.entity_id());
    }

    #[test]
    fn wo_013_format_user_message_preserves_single_newlines_and_reuses_trailing_spaces() {
        let formatted =
            format_user_message_markdown("feat\n需要在设置中支持每个harness设置默认模型");
        assert_eq!(
            formatted.display,
            "feat  \n需要在设置中支持每个harness设置默认模型"
        );

        // Single trailing space only adds one space; two+ trailing spaces add zero.
        assert_eq!(
            format_user_message_markdown("line1 \nline2").display,
            "line1  \nline2"
        );
        assert_eq!(
            format_user_message_markdown("line1  \nline2").display,
            "line1  \nline2"
        );
        assert_eq!(
            format_user_message_markdown("单行无换行").display,
            "单行无换行"
        );
        assert!(format_user_message_markdown("单行无换行").replacements.is_empty());
    }

    #[test]
    fn wo_013_format_user_message_preserves_single_and_multiple_blank_lines() {
        assert_eq!(
            format_user_message_markdown("第一段\n\n第二段").display,
            "第一段  \n<br>\n第二段"
        );
        assert_eq!(
            format_user_message_markdown("第一段\n\n\n第二段").display,
            "第一段  \n<br>\n<br>\n第二段"
        );
        assert_eq!(
            format_user_message_markdown("第一段\n   \n\t\n第二段").display,
            "第一段  \n<br>\n<br>\n第二段"
        );
        // Trailing backslash before blank line must NOT escape `<br>`.
        assert_eq!(
            format_user_message_markdown("C:\\Users\\demo\\\n\n下一段").display,
            "C:\\Users\\demo\\  \n<br>\n下一段"
        );
        // Trailing backslash before single newline must still break cleanly.
        assert_eq!(
            format_user_message_markdown("C:\\Users\\demo\\\n下一行").display,
            "C:\\Users\\demo\\  \n下一行"
        );
    }

    #[test]
    fn wo_013_format_user_message_normalizes_crlf_and_cr() {
        assert_eq!(
            format_user_message_markdown("feat\r\n第二行\r\n\r\n第三行").display,
            "feat  \n第二行  \n<br>\n第三行"
        );
        assert_eq!(
            format_user_message_markdown("a\rb\r\rc").display,
            "a  \nb  \n<br>\nc"
        );
        assert!(
            !format_user_message_markdown("```rust\r\nfn main() {}\r\n```")
                .display
                .contains('\r')
        );
    }

    #[test]
    fn wo_013_format_user_message_does_not_corrupt_code_blocks_or_inline_code() {
        let fenced_backticks = "请看代码：\n```rust\nfn main() {\n    let a = 1;\n\n    let b = 2;\n}\n```\n结束";
        assert_eq!(
            format_user_message_markdown(fenced_backticks).display,
            fenced_backticks,
            "fenced code block lines and internal blank lines must remain untouched"
        );

        let fenced_tildes = "~~~python\ndef f():\n    return 1\n~~~\n\n\n后续";
        assert_eq!(
            format_user_message_markdown(fenced_tildes).display,
            "~~~python\ndef f():\n    return 1\n~~~\n\n<br>后续"
        );

        // Unclosed fence must still protect all following code lines.
        let unclosed = "```sh\necho a\necho b";
        assert_eq!(format_user_message_markdown(unclosed).display, unclosed);

        // Indented code block after blank line must remain untouched.
        let indented = "示例：\n\n    let x = 1;\n    let y = 2;";
        assert_eq!(format_user_message_markdown(indented).display, indented);

        // Multi-line inline code span must NOT get injected trailing spaces inside backticks.
        let multiline_inline = "检查 `foo\nbar` 完成\n下一行";
        assert_eq!(
            format_user_message_markdown(multiline_inline).display,
            "检查 `foo\nbar` 完成  \n下一行"
        );

        // Unclosed single backtick is literal text and must NOT suppress subsequent line breaks.
        let stray_backtick = "这里有个反引号 `\n第二行仍然换行";
        assert_eq!(
            format_user_message_markdown(stray_backtick).display,
            "这里有个反引号 `  \n第二行仍然换行"
        );
    }

    #[test]
    fn wo_013_format_user_message_preserves_markdown_blocks_and_links() {
        // Lists: separate items keep `\n`, continuation line inside item gets hard break,
        // blank line after list terminates the list cleanly.
        let list_msg = "- 第一项\n  延续行\n- 第二项\n\n列表后的正文";
        assert_eq!(
            format_user_message_markdown(list_msg).display,
            "- 第一项  \n  延续行\n- 第二项\n\n列表后的正文"
        );

        // Blockquotes preserve single newlines inside quote, keep blank quote separator.
        let quote_msg = "> 引用第一行\n> 引用第二行\n>\n> 引用第二段";
        assert_eq!(
            format_user_message_markdown(quote_msg).display,
            "> 引用第一行  \n> 引用第二行\n>\n> 引用第二段"
        );

        // GFM table stays intact without trailing spaces injected onto rows.
        let table_msg = "| 列1 | 列2 |\n| --- | --- |\n| a | b |\n\n表后说明";
        assert_eq!(format_user_message_markdown(table_msg).display, table_msg);

        // Headings and URLs stay clean (trailing spaces terminate autolink cleanly).
        let heading_and_link = "# 标题\nhttps://example.com/path\n下一行";
        assert_eq!(
            format_user_message_markdown(heading_and_link).display,
            "# 标题\nhttps://example.com/path  \n下一行"
        );
    }

    #[test]
    fn wo_013_user_message_markdown_bidirectional_offset_mapping_roundtrips_utf8_and_crlf() {
        let raw = "feat\r\n需要在设置中支持默认模型\r\n\r\n第三段正文\n```rust\nlet x = 1;\n```\n尾部";
        let mapped = format_user_message_markdown(raw);

        for needle in [
            "feat",
            "需要在设置中支持默认模型",
            "第三段正文",
            "let x = 1;",
            "尾部",
        ] {
            let raw_start = raw.find(needle).expect("needle in raw");
            let raw_range = raw_start..raw_start + needle.len();
            let disp_range = mapped.raw_to_display_range(raw_range.clone());
            assert_eq!(
                &mapped.display[disp_range.clone()],
                needle,
                "raw_to_display_range must locate exact slice for {needle:?}"
            );
            assert_eq!(
                mapped.display_to_raw_range(disp_range, raw.len()),
                raw_range,
                "display_to_raw_range must round-trip exact raw range for {needle:?}"
            );
            assert_eq!(
                mapped.raw_to_display_offset(raw_start),
                mapped.display.find(needle).expect("needle in display")
            );
            assert_eq!(
                mapped.display_to_raw_offset(
                    mapped.display.find(needle).expect("needle in display"),
                    raw.len()
                ),
                raw_start
            );
        }
    }

    #[test]
    fn wo_015_gfm_table_detection_distinguishes_tables_from_ordinary_pipes_and_code() {
        // Positive GFM table forms (standard, alignment colons, no outer pipes, CRLF, blockquote).
        assert!(contains_gfm_table("| 工单 | 状态 |\n| --- | --- |\n| WO-001 | 完成 |"));
        assert!(contains_gfm_table("| 左 | 中 | 右 |\n| :--- | :---: | ---: |\n| a | b | c |"));
        assert!(contains_gfm_table("A | B\n--- | ---\n1 | 2"));
        assert!(contains_gfm_table("| A | B |\r\n| --- | --- |\r\n| 1 | 2 |"));
        assert!(contains_gfm_table("> | A | B |\n> | --- | --- |\n> | 1 | 2 |"));

        // Negative forms: prose, code with `||`/`-`, horizontal rule after pipe line, single line.
        assert!(!contains_gfm_table("普通多行正文\n第二行\n- 列表项"));
        assert!(!contains_gfm_table("```rust\nif a || b {\n    let x = y - 1;\n}\n```"));
        assert!(!contains_gfm_table("cmd1 | cmd2\n---"));
        assert!(!contains_gfm_table("| 单行无换行 | --- |"));

        // Streaming reparse gate: only fires when a GFM table receives a newline delta.
        let table_md = "| 工单 | 状态 |\n| --- | --- |\n| WO-001 | 完成 |\n";
        assert!(should_reparse_streaming_markdown_table(table_md, " | 完成 |\n"));
        assert!(!should_reparse_streaming_markdown_table(table_md, " | 完成 |"));
        assert!(!should_reparse_streaming_markdown_table(
            "```rust\nif a || b {\n    let x = 1 - 2;\n}\n```",
            "\n}\n"
        ));

        // Finalization gate: catches any multi-line message containing `|`.
        assert!(may_contain_markdown_table("| A | B |\n| --- | --- |\n| 1 | 2 |"));
        assert!(may_contain_markdown_table("A | B\nC | D"));
        assert!(!may_contain_markdown_table("单行含 | 管道符"));
        assert!(!may_contain_markdown_table("多行普通文本\n没有管道符"));
    }

    #[test]
    fn wo_120a_legacy_xml_annotations_parse_for_display_and_quote_only_distinction() {
        use workbench_core::model::format_prompt_with_annotations;

        // 1. Legacy raw XML packed into UserMessage.content (with empty stored annotations)
        //    must parse cleanly into structured annotations and strip raw XML from display body.
        let legacy_xml = concat!(
            "[Inline Annotations (escaped quoted excerpts; you may reference [#N] in your reply to link back)]\n",
            "<user_annotations>\n",
            "<annotation id=\"[#1]\" source=\"src/main.rs\">\n",
            "<quoted_excerpt>\n",
            "if a &lt; b &amp;&amp; c &gt; d\n",
            "</quoted_excerpt>\n",
            "<annotation_note>\n",
            "这里需要加边界校验\n",
            "</annotation_note>\n",
            "</annotation>\n",
            "<annotation id=\"[#2]\">\n",
            "<quoted_excerpt>\n",
            "push_stream_delta\n",
            "</quoted_excerpt>\n",
            "<annotation_note>\n",
            "\n",
            "</annotation_note>\n",
            "</annotation>\n",
            "</user_annotations>\n\n",
            "请按上面批注一起排查"
        );

        let (clean_body, parsed) =
            parse_legacy_xml_annotations_for_display(legacy_xml).expect("legacy xml must parse");
        assert_eq!(clean_body, "请按上面批注一起排查");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].target_item_id, "file-preview:src/main.rs");
        assert_eq!(parsed[0].quote, "if a < b && c > d");
        assert_eq!(parsed[0].note, "这里需要加边界校验");
        assert!(!parsed[0].is_quote_only());
        assert_eq!(parsed[1].quote, "push_stream_delta");
        assert!(parsed[1].is_quote_only());

        // Normal user text without XML passes through untouched.
        assert!(parse_legacy_xml_annotations_for_display("普通提问 <div/>").is_none());
        let (resolved_body, resolved_anns) =
            resolve_display_user_message_annotations(legacy_xml, &[]);
        assert_eq!(resolved_body, "请按上面批注一起排查");
        assert_eq!(resolved_anns.len(), 2);

        // 2. Pure quote-only excerpts vs. noted annotations in prompt formatting & numbering.
        let q1 = DraftAnnotation::new("q-1", "msg-1", 0..10, "excerpt one", "");
        let a1 = DraftAnnotation::new("a-1", "msg-1", 12..24, "excerpt two", "第一条批注");
        let a2 = DraftAnnotation::new("a-2", "msg-2", 0..8, "excerpt three", "第二条批注");
        let mixed = vec![q1.clone(), a1.clone(), a2.clone()];

        let packed_quote_only = format_prompt_with_annotations("帮我看看这段", &[q1.clone()]);
        assert!(packed_quote_only.contains("<referenced_excerpts>"));
        assert!(packed_quote_only.contains("<excerpt>\nexcerpt one\n</excerpt>"));
        assert!(
            !packed_quote_only.contains("<annotation_note>"),
            "pure quote-only excerpt must never emit an empty <annotation_note> tag"
        );
        assert!(!packed_quote_only.contains("<user_annotations>"));

        let packed_mixed = format_prompt_with_annotations("综合处理", &mixed);
        assert!(packed_mixed.contains("<referenced_excerpts>"));
        assert!(packed_mixed.contains("<user_annotations>"));
        assert!(packed_mixed.contains("<annotation id=\"[#1]\">"));
        assert!(packed_mixed.contains("<annotation id=\"[#2]\">"));
        assert!(!packed_mixed.contains("<annotation id=\"[#3]\">"));
        assert_eq!(packed_mixed.matches("<annotation_note>").count(), 2);

        // 3. Partitioning & contiguous renumbering after deleting the first noted annotation.
        let (quotes, noted) = partition_quotes_and_noted_annotations(&mixed);
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].id, "q-1");
        assert_eq!(noted.len(), 2);
        assert_eq!(noted[0].0, 1);
        assert_eq!(noted[0].1.id, "a-1");
        assert_eq!(noted[1].0, 2);
        assert_eq!(noted[1].1.id, "a-2");

        let after_delete: Vec<DraftAnnotation> =
            mixed.into_iter().filter(|a| a.id != "a-1").collect();
        let (quotes_after, noted_after) = partition_quotes_and_noted_annotations(&after_delete);
        assert_eq!(quotes_after.len(), 1);
        assert_eq!(noted_after.len(), 1);
        assert_eq!(noted_after[0].0, 1, "remaining annotation must renumber to #1");
        assert_eq!(noted_after[0].1.id, "a-2");

        // 4. Assistant anchor context skips pure quotes and falls back to legacy XML.
        let transcript = vec![
            TranscriptItem::user("u-legacy", legacy_xml, "10:00"),
            TranscriptItem::assistant("a-reply", "关于 [#1] 的修复说明", "10:01", false),
        ];
        let numbered = resolve_numbered_assistant_annotations(&transcript, "a-reply");
        assert_eq!(numbered.len(), 1);
        assert_eq!(numbered[0].note, "这里需要加边界校验");
    }

    const WO167_REPRO_MESSAGE: &str = concat!(
        "已逐项对照客户端 [ActGuildWarSystem.ts](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/Module/System/ActGuildWarSystem/ActGuildWarSystem.ts#L566-L595)、[ActGuildWarManaSyncWindow.ts](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/UI/GuildWar/Mana/ActGuildWarManaSyncWindow.ts) 与 [ActGuildWarManaWindow.ts](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/UI/GuildWar/Mana/ActGuildWarManaWindow.ts)，校对结果如下：\n",
        "\n",
        "### 一、逐项核对结论\n",
        "\n",
        "| 核对项 | 服务端口径 | 客户端 1.0 当前实现 | 一致性 |\n",
        "|---|---|---|---|\n",
        "| **1. 战力基数** | 关卡（主）队伍全队大数战力总和（不含临时 buff） | `GArcher.calTeamCPSum(Gid.PMainTeam)`（[ActGuildWarSystem.ts:575](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/Module/System/ActGuildWarSystem/ActGuildWarSystem.ts#L575)） | 基本一致（如服务端完全不含戒指/印记临时 buff，需留意 `calArcherDynamicCP` 里的 `BufMarkLev`） |\n",
        "| **2. 等效武器等级** | `ceil(ln(cp) / ln(1.25))`，大数防 float64 溢出，`cp <= 0` 按 `0` | `Math.ceil((Math.log10(cp.shiftedBy(-e).toNumber()) + e) / Math.log10(1.25))`（[L578-580](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/Module/System/ActGuildWarSystem/ActGuildWarSystem.ts#L578-L580)） | 数学等价（换底公式防溢出；建议改为直接用 `Math.log` + `Math.LN10` 除以 `Math.log(1.25)` 消除极端整数边界 `1e-15` 浮点差） |\n",
        "| **3. 分段查表累加** | 首档取 `base.mana`，后续按 `(min(lv, segEnd) - prevLv) * rows[i].mana` 累加，超末档按末档斜率外推，空表或 `<= 0` 兜底 `1` | [L581-591](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/Module/System/ActGuildWarSystem/ActGuildWarSystem.ts#L581-L591) 逻辑逐行一致，最后 `Math.max(1, mana)` | 逻辑一致（小差异：若配置某档 `mana === 0`，客户端 `value <= 0` 会直接 `return null` 导致同步窗空白） |\n",
        "| **4. 展示上限含情报矿加成 `manaCapBp`** | 底层存储值不含加成；服务端组包/展示用 `CurManaCap × (10000 + manaCapBp) / 10000`（类型 3 情报矿万分比加成） | **❌ 明确错位**：魔力池直接展示服务端下发的 `selfMember.curManaCap`（已含 `manaCapBp`），但魔力同步预览 `GetManaSyncPreview()` 算出的 **`syncCap` 未乘 `(10000 + manaCapBp) / 10000`**，却直接和含加成的 `currentCap = member.curManaCap` 比较 `Math.max(currentCap, syncCap)`！ | **❌ 不一致（真实缺陷）** |\n",
        "\n",
        "---\n",
        "\n",
        "### 二、关键缺陷影响（第 4 项 `manaCapBp` 口径错位）\n",
        "\n",
        "一旦己方公会占领了类型 3 情报矿（例如 `+30%` 魔力上限，`manaCapBp = 3000`）：\n",
        "1. 服务端下发的 `selfMember.curManaCap` 是含加成的展示值（如 `540 × 1.3 = 702`）；\n",
        "2. 客户端 `GetManaSyncPreview()` 算出的 `syncCap` 是不含加成的裸表值（即使玩家战力提升后裸值涨到 `600`）；\n",
        "3. 客户端对比 `Math.max(702, 600) = 702`，不仅**同步预览魔力少算了情报矿加成**，点「确认」时还会命中 [ActGuildWarManaSyncWindow.ts:108](file:///C:/Users/cyt4b/Documents/WorkSpace/archer-client/assets/script/UI/GuildWar/Mana/ActGuildWarManaSyncWindow.ts#L108) 的 `first.previewMana <= first.currentCap`，**直接弹“无提升”拦截掉同步请求**，导致占领魔力上限矿期间战力提升不超过 30% 时根本点不了魔力同步！\n",
        "\n",
        "### 三、建议修复方案（极小改动）\n",
        "1. 在 `ActGuildWarSystem.GetManaSyncPreview()` 中读取当前己方公会的类型 3 情报矿加成 `manaCapBp`（`GuildWarBuffSystem` 已实时汇总各公会 `buffType` 加成），将计算出的 `syncCap` 按服务端完全同式 `Math.floor(baseSyncCap * (10000 + manaCapBp) / 10000)` 换算为含加成的展示上限后再与 `currentCap` 比较及展示；\n",
        "2. 顺带将 `weaponLevel` 改为直接用 `Math.log` + `Math.LN10` 除以 `Math.log(1.25)` 与服务端公式完全一致，并允许分段斜率 `>= 0`（最终 `Math.max(1, mana)` 兜底）。\n",
        "\n",
        "需要我现在直接派单把这项修复落地吗？"
    );

    #[test]
    fn wo167_repro_message_selection_recovers_exact_source_range_when_unmapped() {
        assert_eq!(WO167_REPRO_MESSAGE.len(), 4170);

        let repro_selected_plain = concat!(
            "客户端对比 Math.max(702, 600) = 702，不仅同步预览魔力少算了情报矿加成，点「确认」时还会命中 ActGuildWarManaSyncWindow.ts:108 的 first.previewMana <= first.currentCap，直接弹“无提升”拦截掉同步请求，导致占领魔力上限矿期间战力提升不超过 30% 时根本点不了魔力同步！\n",
            "三、建议修复方案（极小改动）\n",
            "在 ActGuildWarSystem.GetManaSyncPreview() 中读取当前己方公会的类型 3 情报矿加成 manaCapBp（GuildWarBuffSystem 已实时汇总各公会 buffType 加成），将计算出的 syncCap 按服务端完全同式 Math.floor(baseSyncCap * (10000 + manaCapBp) / 10000) 换算为含加成的展示上限后再与 currentCap 比较及展示；\n",
            "顺带将 weaponLevel 改为直接用 Math.log + Math.LN10 除以 Math.log(1.25) 与服务端公式完全一致，并允许分段斜率 >= 0（最终 Math.max(1, mana) 兜底）。\n",
            "需要我现在直接派单把这项修复落地吗？"
        );

        let linkified = AnchorLinkifiedMarkdown::unchanged(WO167_REPRO_MESSAGE);
        let mapping = SelectionSourceMapping {
            raw_content: WO167_REPRO_MESSAGE,
            linkified: &linkified,
            user_markdown: None,
            footnote_normalized: None,
            math_normalized: None,
            single_tilde_normalized: None,
        };
        let fallback_bounds = Bounds::new(point(px(240.), px(640.)), gpui::size(px(620.), px(420.)));
        let candidate = SelectionCandidate {
            item_id: "msg-repro-27",
            is_streaming: false,
            mapping,
            primary_is_selecting: false,
            // Simulate `gpui-base` returning `SourceRangeSelection::Unmapped` (`None`).
            primary_display_range: None,
            primary_selected_text: repro_selected_plain.to_string(),
            primary_view_bounds: Some(fallback_bounds),
            nested: Vec::new(),
        };

        let mut caret_queries: Vec<Range<usize>> = Vec::new();
        let selection = assemble_annotatable_selection(
            &[candidate],
            repro_selected_plain,
            Some(point(px(500.), px(720.))),
            |item_id, effective_display_range| {
                assert_eq!(item_id, "msg-repro-27");
                caret_queries.push(effective_display_range.clone());
                Some(Bounds::new(
                    point(px(410.), px(780.)),
                    gpui::size(px(2.), px(22.)),
                ))
            },
        )
        .expect("WO-167 repro selection must resolve to Some(AnnotatableSelection) even when Unmapped");

        let expected_start = WO167_REPRO_MESSAGE
            .find("客户端对比 `Math.max(702, 600) = 702`")
            .expect("repro selection start");
        assert_eq!(selection.target_item_id, "msg-repro-27");
        assert_eq!(selection.source_range, expected_start..WO167_REPRO_MESSAGE.len());
        assert!(selection.extra_ranges.is_empty());
        assert_eq!(selection.quote, repro_selected_plain);
        assert_eq!(selection.anchor_point, point(px(410.), px(780.)));
        assert_eq!(
            caret_queries,
            vec![expected_start..WO167_REPRO_MESSAGE.len()],
            "fallback must pass recovered display range to caret anchor lookup"
        );
        let raw_slice = &WO167_REPRO_MESSAGE[selection.source_range.clone()];
        assert!(raw_slice.starts_with("客户端对比 `Math.max(702, 600) = 702`"));
        assert!(raw_slice.ends_with("需要我现在直接派单把这项修复落地吗？"));

        // Verify additional selections across file:// links, bold, inline code, and GFM table cells.
        let l19_link_and_bold =
            "不仅同步预览魔力少算了情报矿加成，点「确认」时还会命中 ActGuildWarManaSyncWindow.ts:108 的 first.previewMana <= first.currentCap，直接弹“无提升”拦截掉同步请求";
        let l19_range = locate_selected_text_in_markdown(WO167_REPRO_MESSAGE, l19_link_and_bold)
            .expect("mid-L19 selection across bold + file:// link + inline code must map");
        assert!(
            WO167_REPRO_MESSAGE[l19_range.clone()]
                .contains("[ActGuildWarManaSyncWindow.ts:108](file:///")
        );
        assert!(WO167_REPRO_MESSAGE[l19_range].ends_with("直接弹“无提升”拦截掉同步请求"));

        let l01_links =
            "已逐项对照客户端 ActGuildWarSystem.ts、ActGuildWarManaSyncWindow.ts 与 ActGuildWarManaWindow.ts，校对结果如下：";
        let l01_range = locate_selected_text_in_markdown(WO167_REPRO_MESSAGE, l01_links)
            .expect("L01 selection across three file:// links must map");
        assert_eq!(l01_range.start, 0);
        assert!(WO167_REPRO_MESSAGE[l01_range].ends_with("校对结果如下："));

        // Selection inside the nested inline GFM table view must also yield Some(AnnotatableSelection).
        let table_start = WO167_REPRO_MESSAGE
            .find("| 核对项 |")
            .expect("table start");
        let table_end = WO167_REPRO_MESSAGE
            .find("\n\n---")
            .expect("table end");
        let table_cell_quote = "❌ 明确错位：魔力池直接展示服务端下发的 selfMember.curManaCap";
        let nested_candidate = SelectionCandidate {
            item_id: "msg-repro-27",
            is_streaming: false,
            mapping: SelectionSourceMapping {
                raw_content: WO167_REPRO_MESSAGE,
                linkified: &linkified,
                user_markdown: None,
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            primary_is_selecting: false,
            primary_display_range: None,
            primary_selected_text: String::new(),
            primary_view_bounds: Some(fallback_bounds),
            nested: vec![NestedSelectionCandidate {
                span: Some(table_start..table_end),
                is_selecting: false,
                has_display_range: false,
                selected_text: table_cell_quote.to_string(),
                caret_bounds: Some(Bounds::new(
                    point(px(360.), px(420.)),
                    gpui::size(px(120.), px(20.)),
                )),
            }],
        };
        let nested_sel = assemble_annotatable_selection(
            &[nested_candidate],
            table_cell_quote,
            None,
            |_, _| None,
        )
        .expect("selection inside nested GFM table view must return Some(AnnotatableSelection)");
        assert_eq!(nested_sel.target_item_id, "msg-repro-27");
        assert!(nested_sel.source_range.start >= table_start);
        assert!(nested_sel.source_range.end <= table_end);
        assert_eq!(nested_sel.quote, table_cell_quote);
        assert_eq!(nested_sel.anchor_point, point(px(360.), px(420.)));
    }

    #[test]
    fn wo167_fallback_handles_linkified_anchors_user_breaks_collapsed_range_stale_selecting_and_streaming_guard() {
        // 1. Linkified `[#1]` anchor + collapsed `display_to_raw_range` recovers exact raw range,
        //    and an unrelated off-screen entry with stale `is_selecting == true` does NOT block it.
        let anchored_raw = "请核对 [#1] 中的 `syncCap` 展示上限计算逻辑。";
        let anchored_linkified = linkify_annotation_anchors_markdown(anchored_raw, "msg-anchored", 2);
        assert_ne!(anchored_linkified.display, anchored_raw);

        let unrelated_raw = "上方已经滚出视口的旧消息";
        let unrelated_linkified = AnchorLinkifiedMarkdown::unchanged(unrelated_raw);

        let stale_unrelated = SelectionCandidate {
            item_id: "msg-offscreen-stale",
            is_streaming: false,
            mapping: SelectionSourceMapping {
                raw_content: unrelated_raw,
                linkified: &unrelated_linkified,
                user_markdown: None,
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            // Simulates off-screen click leaving `is_selecting == true` with no actual selection.
            primary_is_selecting: true,
            primary_display_range: None,
            primary_selected_text: String::new(),
            primary_view_bounds: None,
            nested: Vec::new(),
        };
        let active_anchored = SelectionCandidate {
            item_id: "msg-anchored",
            is_streaming: false,
            mapping: SelectionSourceMapping {
                raw_content: anchored_raw,
                linkified: &anchored_linkified,
                user_markdown: None,
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            primary_is_selecting: false,
            // Force a degenerate/empty display range so `display_to_raw_range` collapses.
            primary_display_range: Some(12..12),
            primary_selected_text: "[#1] 中的 syncCap 展示上限计算逻辑".to_string(),
            primary_view_bounds: None,
            nested: Vec::new(),
        };

        let sel = assemble_annotatable_selection(
            &[stale_unrelated, active_anchored],
            "[#1] 中的 syncCap 展示上限计算逻辑",
            Some(point(px(300.), px(400.))),
            |_, _| None,
        )
        .expect("stale off-screen is_selecting and collapsed display range must not block pill");
        assert_eq!(sel.target_item_id, "msg-anchored");
        assert_eq!(
            &anchored_raw[sel.source_range.clone()],
            "[#1] 中的 `syncCap` 展示上限计算逻辑"
        );
        assert_eq!(
            sel.anchor_point,
            point(px(300.), px(400.)),
            "must fall back to window cursor anchor when caret and view bounds are unavailable"
        );

        // Also verify `display_text()` fallback tier when `gpui-base` renders linkified `[#1]`
        // as `#1` (without brackets) and reports `Unmapped`.
        let rendered_linkified_cand = SelectionCandidate {
            item_id: "msg-anchored",
            is_streaming: false,
            mapping: SelectionSourceMapping {
                raw_content: anchored_raw,
                linkified: &anchored_linkified,
                user_markdown: None,
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            primary_is_selecting: false,
            primary_display_range: None,
            primary_selected_text: "#1 中的 syncCap 展示上限计算逻辑".to_string(),
            primary_view_bounds: None,
            nested: Vec::new(),
        };
        let rendered_sel = assemble_annotatable_selection(
            &[rendered_linkified_cand],
            "#1 中的 syncCap 展示上限计算逻辑",
            Some(point(px(310.), px(410.))),
            |_, _| None,
        )
        .expect("rendered linkified `#1` anchor text must map back via display_text() fallback");
        assert!(anchored_raw[rendered_sel.source_range.clone()].contains("#1"));
        assert!(anchored_raw[rendered_sel.source_range].ends_with("展示上限计算逻辑"));

        // 2. UserMessage with injected `<br>` blank lines (`format_user_message_markdown`) still
        //    recovers exact raw bytes when `selected_source_range()` returns `None` (`Unmapped`).
        let user_raw = "第一段说明\n\n\n第二段包含 `manaCapBp` 校验";
        let user_md = format_user_message_markdown(user_raw);
        assert!(user_md.display.contains("<br>"));
        let empty_linkified = AnchorLinkifiedMarkdown::unchanged("");
        let user_cand = SelectionCandidate {
            item_id: "user-br",
            is_streaming: false,
            mapping: SelectionSourceMapping {
                raw_content: user_raw,
                linkified: &empty_linkified,
                user_markdown: Some(&user_md),
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            primary_is_selecting: false,
            primary_display_range: None,
            primary_selected_text: "第一段说明\n\n第二段包含 manaCapBp 校验".to_string(),
            primary_view_bounds: Some(Bounds::new(
                point(px(120.), px(220.)),
                gpui::size(px(400.), px(80.)),
            )),
            nested: Vec::new(),
        };
        let user_sel = assemble_annotatable_selection(
            &[user_cand],
            "第一段说明\n\n第二段包含 manaCapBp 校验",
            None,
            |_, _| None,
        )
        .expect("UserMessage with <br> Unmapped selection must resolve cleanly");
        assert_eq!(user_sel.source_range, 0..user_raw.len());

        // 3. Active pointer drag (`primary_is_selecting == true`) on a participating message MUST
        //    still suppress the floating pill until pointer release.
        let dragging_cand = SelectionCandidate {
            item_id: "msg-anchored",
            is_streaming: false,
            mapping: SelectionSourceMapping {
                raw_content: anchored_raw,
                linkified: &anchored_linkified,
                user_markdown: None,
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            primary_is_selecting: true,
            primary_display_range: None,
            primary_selected_text: "展示上限".to_string(),
            primary_view_bounds: Some(Bounds::new(
                point(px(100.), px(200.)),
                gpui::size(px(300.), px(40.)),
            )),
            nested: Vec::new(),
        };
        assert!(
            assemble_annotatable_selection(&[dragging_cand], "展示上限", None, |_, _| None)
                .is_none(),
            "active drag on participating message must keep pill hidden until MouseUp"
        );

        // 4. Hard V3-11 invariant: streaming messages MUST ALWAYS return None even with fallback.
        let streaming_cand = SelectionCandidate {
            item_id: "msg-streaming",
            is_streaming: true,
            mapping: SelectionSourceMapping {
                raw_content: anchored_raw,
                linkified: &anchored_linkified,
                user_markdown: None,
                footnote_normalized: None,
                math_normalized: None,
                single_tilde_normalized: None,
            },
            primary_is_selecting: false,
            primary_display_range: None,
            primary_selected_text: "展示上限".to_string(),
            primary_view_bounds: Some(Bounds::new(
                point(px(100.), px(200.)),
                gpui::size(px(300.), px(40.)),
            )),
            nested: Vec::new(),
        };
        assert!(
            assemble_annotatable_selection(&[streaming_cand], "展示上限", None, |_, _| None)
                .is_none(),
            "streaming assistant reply must never be annotatable"
        );
    }

    #[test]
    fn wo167_selection_action_pill_clamps_bottom_viewport_edge() {
        // Tail selection at/past bottom edge of an 800px viewport must stay visible inside viewport.
        let (x, y, max_w) = compute_selection_action_pill_position(420.0, 860.0, 1280.0, 800.0);
        assert!(x >= 12.0 && x + max_w <= 1280.0 - 12.0 + f32::EPSILON);
        assert!(
            y >= 56.0 && y <= 800.0 - 36.0 - 12.0 + f32::EPSILON,
            "bottom-edge anchor y={y} must be clamped inside visible viewport"
        );

        // Near top bar (`raw_y < 56.0`) flips cleanly below anchor without exceeding bottom edge.
        let (_, y_top, _) = compute_selection_action_pill_position(200.0, 70.0, 1280.0, 800.0);
        assert_eq!(y_top, 94.0);
    }

    #[test]
    fn wo170_offset_mapping_and_wo167_annotation_fallback_roundtrip() {
        // 1. Full 4-stage AssistantMessage mapping chain:
        //    linkified (`[#1]`) -> unreferenced footnote (`[^orphan]:`) -> LaTeX (`\(a ~ b\)`) -> single-tilde (`2~3`, `4~6`).
        let raw = concat!(
            "针对 [#1] 携带节奏（完美贴合每 2~3 天 ~~旧方案~~ 4~6 份），",
            "配合公式 \\(a ~ b\\) 与链接 https://example.com/~alice。\n\n",
            "[^orphan]: 独立脚注每 7~8 天复盘一次。"
        );
        let linkified = linkify_annotation_anchors_markdown(raw, "msg-wo170", 2);
        let footnote_norm =
            rich_markdown::normalize_unreferenced_footnotes(&linkified.display)
                .expect("unreferenced footnote normalized");
        let math_norm =
            math::normalize_latex_markdown(&footnote_norm.display).expect("math normalized");
        let tilde_norm = rich_markdown::normalize_single_tilde_strikethrough(&math_norm.display)
            .expect("single tilde normalized");

        assert!(tilde_norm.display.contains(r"2\~3"));
        assert!(tilde_norm.display.contains("~~旧方案~~"));
        assert!(tilde_norm.display.contains(r"4\~6"));
        assert!(tilde_norm.display.contains("$a ~ b$"));
        assert!(tilde_norm.display.contains("https://example.com/~alice"));
        assert!(tilde_norm.display.contains(r"7\~8"));

        let mapping = SelectionSourceMapping {
            raw_content: raw,
            linkified: &linkified,
            user_markdown: None,
            footnote_normalized: Some(&footnote_norm),
            math_normalized: Some(&math_norm),
            single_tilde_normalized: Some(&tilde_norm),
        };

        for phrase in [
            "携带节奏（完美贴合每 2~3 天 ~~旧方案~~ 4~6 份）",
            "2~3 天",
            "4~6 份",
            "https://example.com/~alice",
            "独立脚注每 7~8 天复盘一次。",
        ] {
            let start = raw.find(phrase).expect("phrase present in raw");
            let end = start + phrase.len();
            let disp = mapping.raw_to_display_range(start..end);
            assert!(
                mapping.display_text().is_char_boundary(disp.start)
                    && mapping.display_text().is_char_boundary(disp.end)
            );
            assert_eq!(
                mapping.display_to_raw_range(disp, ),
                start..end,
                "4-stage raw<->display roundtrip failed for {phrase:?}"
            );
        }

        // 2. WO-167 fallback selection recovery when `gpui-base` returns `Unmapped` (`None`) on prose
        //    containing `2~3`, `~~旧方案~~`, and `4~6`, plus mapped selection roundtrip.
        let selected_plain = "携带节奏（完美贴合每 2~3 天 旧方案 4~6 份）";
        let unmapped_cand = SelectionCandidate {
            item_id: "msg-wo170",
            is_streaming: false,
            mapping,
            primary_is_selecting: false,
            primary_display_range: None,
            primary_selected_text: selected_plain.to_string(),
            primary_view_bounds: Some(Bounds::new(
                point(px(200.), px(300.)),
                gpui::size(px(500.), px(120.)),
            )),
            nested: Vec::new(),
        };
        let mut queried_display_ranges = Vec::new();
        let recovered = assemble_annotatable_selection(
            &[unmapped_cand],
            selected_plain,
            None,
            |_, eff_disp| {
                queried_display_ranges.push(eff_disp.clone());
                Some(Bounds::new(
                    point(px(320.), px(340.)),
                    gpui::size(px(2.), px(20.)),
                ))
            },
        )
        .expect("WO-167 fallback must recover single-tilde prose range");
        assert_eq!(
            &raw[recovered.source_range.clone()],
            "携带节奏（完美贴合每 2~3 天 ~~旧方案~~ 4~6 份）"
        );
        assert_eq!(
            queried_display_ranges,
            vec![
                SelectionSourceMapping {
                    raw_content: raw,
                    linkified: &linkified,
                    user_markdown: None,
                    footnote_normalized: Some(&footnote_norm),
                    math_normalized: Some(&math_norm),
                    single_tilde_normalized: Some(&tilde_norm),
                }
                .raw_to_display_range(recovered.source_range.clone())
            ]
        );

        // 3. Multi-line UserMessage with `<br>` blank lines + single-tilde ranges roundtrips cleanly.
        let user_raw = "第一行：每 2~3 天\n\n\n第二行：带 4~6 份（保留 ~~旧方案~~）";
        let user_md = format_user_message_markdown(user_raw);
        let user_tilde = rich_markdown::normalize_single_tilde_strikethrough(&user_md.display)
            .expect("user message single tilde normalized");
        let empty_linkified = AnchorLinkifiedMarkdown::unchanged("");
        let user_mapping = SelectionSourceMapping {
            raw_content: user_raw,
            linkified: &empty_linkified,
            user_markdown: Some(&user_md),
            footnote_normalized: None,
            math_normalized: None,
            single_tilde_normalized: Some(&user_tilde),
        };
        let tail = "带 4~6 份";
        let tail_start = user_raw.find(tail).unwrap();
        let tail_end = tail_start + tail.len();
        let disp_tail = user_mapping.raw_to_display_range(tail_start..tail_end);
        assert_eq!(&user_mapping.display_text()[disp_tail.clone()], r"带 4\~6 份");
        assert_eq!(user_mapping.display_to_raw_range(disp_tail), tail_start..tail_end);
    }

    #[test]
    fn wo170_headless_single_tilde_strikethrough_streaming_and_annotations() {
        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let theme = GpuiTheme::new(ThemeMode::Light, FontConfig::detect(cx));

            // 1. Confirm raw unnormalized bug in gpui-base (`gfm_strikethrough_single_tilde = true`):
            //    without our preprocessor, `2~3 天带 4~6` consumes both `~` as strikethrough
            //    delimiters so `~` disappears from rendered text (`23 天带 46`).
            let repro = "携带节奏（完美贴合每 2~3 天带 4~6 份）：";
            let raw_tv = cx.new(|cx| TextViewState::markdown(repro, cx));
            let raw_rendered = raw_tv.read(cx).rendered_text();
            assert_eq!(
                raw_rendered.as_str(),
                "携带节奏（完美贴合每 23 天带 46 份）：\n",
                "unnormalized gpui-base ParseOptions::gfm() baseline must misparse single `~` as strikethrough"
            );
            let first_raw_tilde = repro.find('~').unwrap();
            assert!(
                raw_rendered
                    .range_for_source(first_raw_tilde..first_raw_tilde + 1)
                    .is_none(),
                "consumed single-tilde strikethrough delimiter has no rendered character in raw parse"
            );

            // 2. With WO-170 preprocessing through `TranscriptTextViewCache::ensure_message`:
            //    exact literal `~` preserved, both `\~` map to rendered `"~"`, and `raw_content` untouched.
            let mut cache = TranscriptTextViewCache::default();
            let tv_repro = cache.ensure_message("thr-wo170", "msg-repro", repro, false, 0, cx);
            {
                let tv = tv_repro.read(cx);
                let rendered = tv.rendered_text();
                assert_eq!(rendered.as_str(), format!("{repro}\n"));
                let first_disp = cache
                    .get("msg-repro")
                    .unwrap()
                    .raw_to_display_range(first_raw_tilde..first_raw_tilde + 1);
                let first_rendered = rendered
                    .range_for_source(first_disp)
                    .expect("escaped single `~` must map to a literal rendered `~`");
                assert_eq!(&rendered.as_str()[first_rendered], "~");
            }
            tv_repro.update(cx, |tv, cx| tv.select_all(cx));
            assert_eq!(
                tv_repro.read(cx).selected_text(),
                format!("{repro}\n"),
                "plain copy must preserve literal `~` with zero leaked backslashes"
            );
            assert_eq!(cache.get("msg-repro").unwrap().raw_content, repro);

            // 3. Standard `~~删除线~~` preserved as strikethrough (`~~` delimiters consumed, inner text rendered).
            let strike_raw = "保留 ~~删除线~~ 语法";
            let tv_strike =
                cache.ensure_message("thr-wo170", "msg-strike", strike_raw, false, 0, cx);
            assert_eq!(cache.get("msg-strike").unwrap().display_text(), strike_raw);
            {
                let tv = tv_strike.read(cx);
                let rendered = tv.rendered_text();
                assert_eq!(rendered.as_str(), "保留 删除线 语法\n");
                let open_dd = strike_raw.find("~~").unwrap();
                assert!(
                    rendered.range_for_source(open_dd..open_dd + 2).is_none(),
                    "double-tilde strikethrough opening delimiter must be consumed by Delete node"
                );
                let inner_start = strike_raw.find("删除线").unwrap();
                let inner_r = rendered
                    .range_for_source(inner_start..inner_start + "删除线".len())
                    .expect("strikethrough inner text must map cleanly");
                assert_eq!(&rendered.as_str()[inner_r], "删除线");
            }

            // 4. Mixed scenario (`每 2~3 天 ~~旧方案~~ 4~6 份`): ONLY `~~旧方案~~` consumes `~~` as
            //    strikethrough while both `2~3` and `4~6` render literal `~`.
            let mixed_raw = "每 2~3 天 ~~旧方案~~ 4~6 份";
            let tv_mixed = cache.ensure_message("thr-wo170", "msg-mixed", mixed_raw, false, 0, cx);
            {
                let entry = cache.get("msg-mixed").unwrap();
                let tv = tv_mixed.read(cx);
                let rendered = tv.rendered_text();
                assert_eq!(rendered.as_str(), "每 2~3 天 旧方案 4~6 份\n");
                let open_dd_disp = entry.display_text().find("~~").unwrap();
                assert!(
                    rendered
                        .range_for_source(open_dd_disp..open_dd_disp + 2)
                        .is_none(),
                    "~~旧方案~~ delimiter must still parse as strikethrough in mixed prose"
                );
                let r1 = entry.raw_to_display_range(
                    mixed_raw.find("2~3").unwrap()..mixed_raw.find("2~3").unwrap() + "2~3".len(),
                );
                let r2 = entry.raw_to_display_range(
                    mixed_raw.find("4~6").unwrap()..mixed_raw.find("4~6").unwrap() + "4~6".len(),
                );
                assert_eq!(&rendered.as_str()[rendered.range_for_source(r1).unwrap()], "2~3");
                assert_eq!(&rendered.as_str()[rendered.range_for_source(r2).unwrap()], "4~6");
            }

            // 5. Protected constructs (fenced code ```/~~~, inline code, math, URL/autolink, `\~`).
            let protected_raw = concat!(
                "正文每 2~3 天带 4~6 份，行内 `~/a~b`，链接 https://example.com/~alice 与 <https://example.com/~bob>，",
                "已转义 7\\~8，公式 $a ~ b$。\n\n",
                "```sh\ncd ~/work\necho 2~3\n```\n\n",
                "~~~\n每 2~3 天\n~~~"
            );
            let tv_prot =
                cache.ensure_message("thr-wo170", "msg-protected", protected_raw, false, 0, cx);
            let prot_rendered = tv_prot.read(cx).rendered_text().as_str().to_string();
            assert!(prot_rendered.contains("正文每 2~3 天带 4~6 份"));
            assert!(prot_rendered.contains("~/a~b"));
            assert!(prot_rendered.contains("https://example.com/~alice"));
            assert!(prot_rendered.contains("https://example.com/~bob"));
            assert!(prot_rendered.contains("已转义 7~8"));
            assert!(prot_rendered.contains("cd ~/work"));
            assert!(prot_rendered.contains("echo 2~3"));
            assert!(prot_rendered.contains("每 2~3 天"));
            assert!(!prot_rendered.contains(r"\~"));

            // 6. User message (`ensure_user_message`), Callout, Nested GFM table + TableLightbox,
            //    and Markdown FilePreview all render literal `~` with zero false strikethrough.
            let user_raw = "计划：\n每 2~3 天带 4~6 份\n~~旧安排~~";
            let tv_user = cache.ensure_user_message("thr-wo170", "user-wo170", user_raw, cx);
            assert_eq!(
                tv_user.read(cx).rendered_text().as_str(),
                "计划：\n每 2~3 天带 4~6 份\n旧安排\n"
            );

            let table_raw = "| 节奏 | 方案 |\n| --- | --- |\n| 每 2~3 天 | 带 4~6 份 ~~旧方案~~ |";
            let table_norm = rich_markdown::normalize_single_tilde_strikethrough(table_raw)
                .expect("table single tilde normalized");
            let tv_table = cx.new(|cx| TextViewState::markdown(&table_norm.display, cx));
            let table_rendered = tv_table.read(cx).rendered_text().as_str().to_string();
            assert!(table_rendered.contains("每 2~3 天"));
            assert!(table_rendered.contains("带 4~6 份 旧方案"));
            assert!(!table_rendered.contains(r"\~"));

            let callout_raw = "> [!NOTE]\n> 携带节奏（每 2~3 天带 4~6 份）";
            let callout_norm = rich_markdown::normalize_single_tilde_strikethrough(callout_raw)
                .expect("callout single tilde normalized");
            let tv_callout = cx.new(|cx| TextViewState::markdown(&callout_norm.display, cx));
            let callout_rendered = tv_callout.read(cx).rendered_text().as_str().to_string();
            assert!(callout_rendered.contains("携带节奏（每 2~3 天带 4~6 份）"));
            assert!(!callout_rendered.contains(r"\~"));

            let md_doc = workbench_core::model::FilePreviewDocument {
                workspace_root: ".".into(),
                relative_path: "plan.md".into(),
                display_name: "plan.md".into(),
                is_workspace_relative: true,
                total_bytes: repro.len() as u64,
                truncated: false,
                content: workbench_core::model::FilePreviewContent::Markdown {
                    raw_markdown: repro.into(),
                },
            };
            let preview = crate::right_panel::files::CachedFilePreview::from_document(md_doc, cx);
            assert_eq!(
                preview
                    .text_view
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .rendered_text()
                    .as_str(),
                format!("{repro}\n")
            );
            let preview_tail_start = repro.find("4~6 份").unwrap();
            let preview_tail_end = preview_tail_start + "4~6 份".len();
            assert!(preview.reveal_source_range(preview_tail_start..preview_tail_end, cx));

            // 7. Streaming `push_stream_delta` across split `~`, split `~~`, and late-closed inline code.
            let stream_chunks = [
                "保留 ~",
                "~旧方案~",
                "~，每 2",
                "~",
                "3 天带 4",
                "~6 份，路径 `~/a",
                "` 结束。",
            ];
            let mut acc = stream_chunks[0].to_string();
            let tv_stream = cache.ensure_message("thr-wo170", "msg-stream", &acc, true, 0, cx);
            let stream_id = tv_stream.entity_id();
            for chunk in &stream_chunks[1..] {
                acc.push_str(chunk);
                assert!(cache.push_stream_delta("msg-stream", chunk, cx));
            }
            let tv_stream_final =
                cache.ensure_message("thr-wo170", "msg-stream", &acc, false, 0, cx);
            assert_eq!(
                tv_stream_final.entity_id(),
                stream_id,
                "streaming single-tilde normalization must keep the same Entity<TextViewState>"
            );
            assert_eq!(
                tv_stream_final.read(cx).rendered_text().as_str(),
                "保留 旧方案，每 2~3 天带 4~6 份，路径 ~/a 结束。\n"
            );

            // 8. Annotation range highlights & reveal_source_range align accurately across escaped `~`.
            let target_after_tildes = "4~6 份";
            let raw_start = repro.find(target_after_tildes).unwrap();
            let raw_end = raw_start + target_after_tildes.len();
            let disp_range = cache
                .get("msg-repro")
                .unwrap()
                .raw_to_display_range(raw_start..raw_end);
            assert_eq!(
                cache
                    .get("msg-repro")
                    .unwrap()
                    .display_to_raw_range(disp_range.clone()),
                raw_start..raw_end
            );
            let rendered_slice = {
                let tv = tv_repro.read(cx);
                let rendered = tv.rendered_text();
                let r = rendered
                    .range_for_source(disp_range)
                    .expect("escaped tilde source range must map onto rendered text");
                rendered.as_str()[r].to_string()
            };
            assert_eq!(
                rendered_slice, target_after_tildes,
                "gpui-base source-to-rendered range must point to exact literal `4~6 份`"
            );

            let ann = DraftAnnotation::new(
                "ann-wo170",
                "msg-repro",
                raw_start..raw_end,
                target_after_tildes,
                "核对份数范围",
            );
            let thread = sample_thread(
                "thr-wo170",
                vec![
                    TranscriptItem::assistant("msg-repro", repro, "10:00", false),
                    TranscriptItem::user("user-wo170", user_raw, "10:01"),
                ],
            );
            cache.sync_range_highlights(
                &thread,
                std::slice::from_ref(&ann),
                Some("ann-wo170"),
                None,
                &theme,
                cx,
            );
            assert_eq!(
                cache
                    .get("msg-repro")
                    .unwrap()
                    .applied_highlight_sig
                    .len(),
                1,
                "RangeHighlight after escaped single tildes must apply cleanly"
            );
            assert!(cache.reveal_source_range("msg-repro", raw_start..raw_end, cx));

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless WO-170 GPUI verification must execute"
        );
    }

    #[test]
    fn wo173_user_message_bubble_skill_range_highlights_and_priority() {
        use std::sync::{Arc, Mutex};

        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let dark_theme = GpuiTheme::new(ThemeMode::Dark, FontConfig::detect(cx));
            let light_theme = GpuiTheme::new(ThemeMode::Light, FontConfig::detect(cx));
            let mut cache = TranscriptTextViewCache::default();

            let user_raw = concat!(
                "先用 $workorder 与 /skill:systematic-debugging，最后跑 /workorder\n",
                "忽略行内 `$workorder` 与 $PATH，以及代码块：\n",
                "```\n/workorder $workorder\n```"
            );
            let _ = cache.ensure_user_message("thr-wo173", "user-1", user_raw, cx);

            let mut known = BTreeSet::new();
            known.insert("workorder".to_string());

            let ann_start = user_raw.find("$workorder").unwrap();
            let ann_end = ann_start + "$workorder".len();
            let draft_ann = DraftAnnotation::new(
                "ann-wo173",
                "user-1",
                ann_start..ann_end,
                "$workorder",
                "核对技能名",
            );

            let thread = sample_thread(
                "thr-wo173",
                vec![TranscriptItem::user("user-1", user_raw, "15:00")],
            );

            cache.sync_range_highlights_with_skills(
                &thread,
                std::slice::from_ref(&draft_ann),
                None,
                None,
                &known,
                &dark_theme,
                cx,
            );
            let sig_dark = cache
                .get("user-1")
                .expect("cached user bubble")
                .applied_highlight_sig
                .clone();
            // 3 skill highlights (`$workorder`, `/skill:systematic-debugging`, `/workorder`)
            // inserted FIRST (kind=4, lowest priority), followed by 1 draft annotation (kind=1).
            assert_eq!(sig_dark.len(), 4);
            assert_eq!(sig_dark[0].2, 4);
            assert_eq!(sig_dark[1].2, 4);
            assert_eq!(sig_dark[2].2, 4);
            assert_eq!(sig_dark[3].2, 1);
            assert_eq!(&user_raw[sig_dark[0].0..sig_dark[0].1], "$workorder");
            assert_eq!(
                &user_raw[sig_dark[1].0..sig_dark[1].1],
                "/skill:systematic-debugging"
            );
            assert_eq!(&user_raw[sig_dark[2].0..sig_dark[2].1], "/workorder");

            // Switching Dark -> Light updates the skill highlight signature (kind=5) to refresh bg tint.
            cache.sync_range_highlights_with_skills(
                &thread,
                &[],
                None,
                None,
                &known,
                &light_theme,
                cx,
            );
            let sig_light = cache
                .get("user-1")
                .expect("cached user bubble")
                .applied_highlight_sig
                .clone();
            assert_eq!(sig_light.len(), 3);
            assert!(sig_light.iter().all(|(_, _, k)| *k == 5));

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless WO-173 Wish Slip skill highlight test must execute"
        );
    }

    #[test]
    fn wo176_selection_pin_fact_command_and_floating_pill_migration() {
        use crate::layout::build_pin_selection_fact_command;
        use workbench_core::command::UiCommand;
        use workbench_core::context::{FactKind, FactScopeKind, MAX_PROPOSAL_CONTENT_BYTES};

        // 1. Exact trimmed selection excerpt (including internal newlines) maps to thread-scoped AddPinnedFact.
        let sel = AnnotatableSelection {
            target_item_id: "msg-wo176-42".into(),
            source_range: 4..36,
            extra_ranges: Vec::new(),
            quote: "  严禁修改线上端口 8443\n保持数据库完全向后兼容  \n".into(),
            anchor_point: point(px(320.), px(240.)),
        };
        let cmd = build_pin_selection_fact_command("thr-wo176", &sel)
            .expect("valid excerpt must succeed")
            .expect("non-empty excerpt must produce AddPinnedFact");
        assert_eq!(
            cmd,
            UiCommand::AddPinnedFact {
                scope_kind: FactScopeKind::Thread,
                thread_id: Some("thr-wo176".into()),
                project_id: None,
                fact_kind: FactKind::UserVerbatim,
                content: "严禁修改线上端口 8443\n保持数据库完全向后兼容".into(),
                source_item_id: Some("msg-wo176-42".into()),
                source_item_seq: None,
            }
        );

        // 2. Whitespace-only selection is a clean no-op (`Ok(None)`).
        let blank_sel = AnnotatableSelection {
            quote: "  \n\t  ".into(),
            ..sel.clone()
        };
        assert_eq!(
            build_pin_selection_fact_command("thr-wo176", &blank_sel),
            Ok(None)
        );

        // 3. Managed secret scan blocks leaking credentials with upgraded「固定事实」surface label.
        let leaky = format!("{}1234567890abcdef1234567890abcdef1234", "ghp_");
        let secret_sel = AnnotatableSelection {
            quote: format!("token={leaky}"),
            ..sel.clone()
        };
        let secret_err = build_pin_selection_fact_command("thr-wo176", &secret_sel)
            .expect_err("secret-bearing selection must be blocked");
        assert!(
            secret_err.contains("固定事实"),
            "secret error should reference upgraded surface label, got: {secret_err}"
        );

        // 4. Selection exceeding single-fact edit cap is refused without silent truncation.
        let huge_sel = AnnotatableSelection {
            quote: "A".repeat(MAX_PROPOSAL_CONTENT_BYTES + 1),
            ..sel
        };
        assert!(
            build_pin_selection_fact_command("thr-wo176", &huge_sel).is_err(),
            "oversized selection must be rejected rather than silently truncated"
        );

        // 5. Floating selection pill carries「固定事实」(with IconName::Pin) alongside「批注」,
        //    and the old message-bottom pin button is removed from `thread/mod.rs`.
        let forbidden_legacy = concat!("必", "留");
        let ann_raw = include_str!("annotations.rs").replace("\r\n", "\n");
        let ann_prod = ann_raw
            .split("#[cfg(test)]\nmod ")
            .next()
            .expect("annotations prod");
        assert!(ann_prod.contains("btn-selection-annotate"));
        assert!(ann_prod.contains("btn-selection-pin-fact"));
        assert!(ann_prod.contains("IconName::Pin"));
        assert!(ann_prod.contains(".child(\"固定事实\")"));
        assert!(ann_prod.contains("this.pin_selection_as_fact("));
        assert!(!ann_prod.contains(forbidden_legacy));

        let thread_raw = include_str!("mod.rs").replace("\r\n", "\n");
        let thread_prod = thread_raw
            .split("#[cfg(test)]\nmod ")
            .next()
            .expect("thread/mod.rs prod");
        assert!(!thread_prod.contains("render_message_pin_fact_button"));
        assert!(!thread_prod.contains("btn-pin-fact-msg-"));
        assert!(!thread_prod.contains(forbidden_legacy));

        let compose_raw = include_str!("../layout/compose.rs").replace("\r\n", "\n");
        let compose_prod = compose_raw
            .split("#[cfg(test)]\nmod ")
            .next()
            .expect("layout/compose.rs prod");
        assert!(compose_prod.contains("已添加为本会话固定事实（待下一轮同步）"));
        assert!(compose_prod.contains("TextSelection::clear(window, cx)"));
        assert!(!compose_prod.contains(forbidden_legacy));
    }

    #[test]
    fn wo183_text_view_cache_400_turns_retain_highlights_and_numbered_annotations() {
        use std::sync::{Arc, Mutex};

        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let theme = GpuiTheme::new(ThemeMode::Dark, FontConfig::detect(cx));
            let mut cache = TranscriptTextViewCache::default();

            let mut items = Vec::with_capacity(1210);
            for turn in 0..400usize {
                let mut user_anns = Vec::new();
                if turn > 0 && turn % 100 == 0 {
                    let prev_asst_id = format!("a-{}", turn - 1);
                    user_anns.push(DraftAnnotation::new(
                        format!("quote-only-{turn}"),
                        prev_asst_id.clone(),
                        0..6,
                        "回答",
                        "",
                    ));
                    user_anns.push(DraftAnnotation::new(
                        format!("ann-{turn}"),
                        prev_asst_id,
                        0..12,
                        "回答内容",
                        format!("核对第 {turn} 轮批注"),
                    ));
                }
                let user_text = if turn % 50 == 0 {
                    format!("第 {turn} 轮：请运行 $workorder 检查模块 {turn}")
                } else {
                    format!("第 {turn} 轮：检查模块 {turn}")
                };
                items.push(TranscriptItem::user_with_attachments(
                    format!("u-{turn}"),
                    user_text,
                    "10:00",
                    Vec::new(),
                    user_anns,
                ));
                items.push(TranscriptItem::system_notice(
                    format!("n-{turn}"),
                    format!("日志 {turn}"),
                    "10:00",
                ));
                items.push(TranscriptItem::assistant(
                    format!("a-{turn}"),
                    format!("回答内容：已完成第 {turn} 轮模块处理 [#1]。"),
                    "10:01",
                    false,
                ));
            }
            assert_eq!(items.len(), 1200);

            let mut thread = sample_thread("thr-wo183-ann", items);
            let mut known_skills = BTreeSet::new();
            known_skills.insert("workorder".to_string());

            // Mount ONLY 6 visible entries (top of scrolled thread + tail), leaving 1194 offscreen.
            for &ix in &[0usize, 2, 299, 300, 302, 1199] {
                match &thread.transcript[ix] {
                    TranscriptItem::UserMessage { id, content, .. } => {
                        let _ = cache.ensure_user_message(&thread.id, id, content, cx);
                    }
                    TranscriptItem::AssistantMessage {
                        id,
                        content,
                        is_streaming,
                        ..
                    } => {
                        let _ = cache.ensure_message(&thread.id, id, content, *is_streaming, 1, cx);
                    }
                    _ => {}
                }
            }
            assert_eq!(cache.len(), 6);
            assert!(cache.len() <= TEXT_VIEW_CAPACITY);

            let draft = DraftAnnotation::new("draft-1", "a-399", 0..12, "回答内容", "草稿核对");

            // First frame builds the thread index once and prunes once.
            cache.retain_thread_items(&thread);
            cache.sync_range_highlights_with_skills(
                &thread,
                std::slice::from_ref(&draft),
                None,
                Some(("a-0", 0..12)),
                &known_skills,
                &theme,
                cx,
            );
            assert_eq!(cache.index_rebuild_count(), 1);
            assert_eq!(cache.retain_prune_count(), 1);
            assert_eq!(cache.len(), 6);

            // Verify mounted entries received exact layered highlights while offscreen stayed unmounted.
            let u0_sig = &cache.get("u-0").unwrap().applied_highlight_sig;
            assert_eq!(u0_sig.len(), 1);
            assert_eq!(u0_sig[0].2, 4, "mounted u-0 must receive dark skill highlight");
            let a0_sig = &cache.get("a-0").unwrap().applied_highlight_sig;
            assert_eq!(a0_sig.len(), 1);
            assert_eq!(a0_sig[0].2, 3, "mounted a-0 must receive search highlight");
            let a99_idx = 299;
            assert_eq!(thread.transcript[a99_idx].id(), "a-99");
            let a99_sig = &cache.get("a-99").unwrap().applied_highlight_sig;
            assert_eq!(
                a99_sig.len(),
                2,
                "mounted a-99 must receive both submitted annotations from u-100"
            );
            assert!(a99_sig.iter().all(|(_, _, k)| *k == 0));
            let a399_sig = &cache.get("a-399").unwrap().applied_highlight_sig;
            assert_eq!(a399_sig.len(), 1);
            assert_eq!(a399_sig[0].2, 1, "mounted a-399 must receive draft highlight");
            assert!(
                cache.get("u-50").is_none() && cache.get("a-199").is_none(),
                "offscreen messages must never be mounted into TextView cache"
            );

            // Steady-state frames (20x) + O(1) numbered assistant lookups must NEVER rebuild or re-prune.
            for _ in 0..20 {
                cache.retain_thread_items(&thread);
                cache.sync_range_highlights_with_skills(
                    &thread,
                    std::slice::from_ref(&draft),
                    None,
                    Some(("a-0", 0..12)),
                    &known_skills,
                    &theme,
                    cx,
                );
                for target_id in ["a-0", "a-100", "a-200", "a-300", "a-399"] {
                    assert_eq!(
                        cache.numbered_assistant_annotations(&thread, target_id),
                        resolve_numbered_assistant_annotations(&thread.transcript, target_id),
                        "cached numbered annotations must match full scan for {target_id}"
                    );
                }
            }
            assert_eq!(cache.index_rebuild_count(), 1);
            assert_eq!(cache.retain_prune_count(), 1);

            // Invalidation 1: Append new user turn with a new submitted annotation targeting `a-399`
            // plus a follow-up assistant reply -> cache rebuilds once and updates highlights & lookups.
            let new_ann = DraftAnnotation::new(
                "ann-400",
                "a-399",
                0..12,
                "回答内容",
                "新增第 400 轮批注",
            );
            thread.transcript.push(TranscriptItem::user_with_attachments(
                "u-400",
                "请处理新增批注",
                "10:10",
                Vec::new(),
                vec![new_ann.clone()],
            ));
            thread.transcript.push(TranscriptItem::assistant(
                "a-400",
                "已按 [#1] 处理完毕",
                "10:11",
                false,
            ));
            cache.retain_thread_items(&thread);
            cache.sync_range_highlights_with_skills(
                &thread,
                &[],
                None,
                None,
                &known_skills,
                &theme,
                cx,
            );
            assert_eq!(cache.index_rebuild_count(), 2);
            assert_eq!(cache.retain_prune_count(), 2);
            let a399_after = &cache.get("a-399").unwrap().applied_highlight_sig;
            assert_eq!(a399_after.len(), 1);
            assert_eq!(a399_after[0].2, 0, "new submitted annotation must appear on a-399");
            assert_eq!(
                cache.numbered_assistant_annotations(&thread, "a-400"),
                vec![new_ann]
            );
            assert_eq!(
                cache.numbered_assistant_annotations(&thread, "a-400"),
                resolve_numbered_assistant_annotations(&thread.transcript, "a-400")
            );

            // Invalidation 2: Streaming message appended & finalized updates protected_items cleanly.
            thread.transcript.push(TranscriptItem::assistant(
                "a-stream-401",
                "流式输出",
                "10:12",
                true,
            ));
            cache.retain_thread_items(&thread);
            cache.sync_range_highlights_with_skills(
                &thread,
                &[],
                None,
                None,
                &known_skills,
                &theme,
                cx,
            );
            assert_eq!(cache.index_rebuild_count(), 3);
            assert!(cache.protected_items.contains("a-stream-401"));

            thread.transcript.last_mut().unwrap().finish_streaming();
            cache.sync_range_highlights_with_skills(
                &thread,
                &[],
                None,
                None,
                &known_skills,
                &theme,
                cx,
            );
            assert_eq!(cache.index_rebuild_count(), 4);
            assert!(!cache.protected_items.contains("a-stream-401"));

            // Invalidation 3: Prepending earlier history updates index and keeps mounted entries intact.
            let older_ann = DraftAnnotation::new(
                "ann-pre",
                "a-pre-0",
                0..6,
                "旧回复",
                "历史批注",
            );
            thread.transcript.splice(
                0..0,
                vec![
                    TranscriptItem::user_with_attachments(
                        "u-pre-1",
                        "更早历史",
                        "08:00",
                        Vec::new(),
                        vec![older_ann.clone()],
                    ),
                    TranscriptItem::assistant("a-pre-1", "更早回答 [#1]", "08:01", false),
                ],
            );
            cache.retain_thread_items(&thread);
            assert_eq!(cache.index_rebuild_count(), 5);
            assert_eq!(cache.len(), 6);
            assert_eq!(
                cache.numbered_assistant_annotations(&thread, "a-pre-1"),
                vec![older_ann]
            );

            // Invalidation 4: Dropping a message during resync prunes its stale TextView entry.
            let removed = thread.transcript.pop().unwrap();
            let _ = cache.ensure_message(&thread.id, removed.id(), "stale", false, 0, cx);
            assert!(cache.get(removed.id()).is_some());
            cache.retain_thread_items(&thread);
            assert!(cache.get(removed.id()).is_none());

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(
            *verified.lock().unwrap(),
            "headless WO-183 TextView cache verification must execute"
        );
    }

    #[test]
    fn wo183_r1_mid_transcript_mutations_invalidate_text_view_index_via_revision() {
        use workbench_core::model::{
            HarnessKind, SequencedTranscriptItem, ThreadRunState, ThreadSummary, ToolCallRecord,
            ToolPayload, ToolStatus, TurnMetrics, UnifiedDiffFile, WorkbenchStore,
        };
        use workbench_core::theme::ToolCategory;

        let mut store = WorkbenchStore::empty_state();
        let mut transcript = Vec::with_capacity(1208);
        for turn in 0..400usize {
            let user_msg = if turn == 10 {
                "检查目标 foo_bar 模块".to_string()
            } else {
                format!("第 {turn} 轮问题")
            };
            transcript.push(TranscriptItem::user(
                format!("u-{turn}"),
                user_msg,
                "10:00",
            ));
            transcript.push(TranscriptItem::system_notice(
                format!("n-{turn}"),
                format!("步骤 {turn}"),
                "10:00",
            ));
            transcript.push(TranscriptItem::assistant(
                format!("a-{turn}"),
                format!("第 {turn} 轮回复"),
                "10:01",
                false,
            ));
        }
        transcript.push(TranscriptItem::tool_call(ToolCallRecord {
            id: "t-mid-diff".into(),
            category: ToolCategory::Edit,
            tool_name: "edit_file".into(),
            summary: "修改中段文件".into(),
            status: ToolStatus::Running,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Diff { files: Vec::new() },
            expanded: false,
        }));
        for pad in 1..=5usize {
            transcript.push(TranscriptItem::tool_call(ToolCallRecord {
                id: format!("t-pad-{pad}"),
                category: ToolCategory::Read,
                tool_name: "read_file".into(),
                summary: format!("pad-{pad}"),
                status: ToolStatus::Running,
                line_count: None,
                duration_ms: None,
                payload: ToolPayload::Text { detail: String::new() },
                expanded: false,
            }));
        }
        let total_len = transcript.len();
        assert_eq!(transcript[total_len - 6].id(), "t-mid-diff");

        store.threads.push(ThreadSummary {
            id: "thr-wo183-r1-ann".into(),
            workspace_id: store.active_workspace_id.clone(),
            title: "R1 索引失效测试".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: None,
            thinking_level: None,
            state: ThreadRunState::Running {
                action_summary: "运行中".into(),
            },
            updated_label: "刚刚".into(),
            updated_at_ms: 60_000,
            turn_metrics: TurnMetrics::default(),
            pending_interactions: Vec::new(),
            transcript,
            archived_history_pages: Vec::new(),
            total_transcript_items: total_len,
            earliest_loaded_seq: Some(1),
            latest_loaded_seq: Some(total_len as i64),
            has_older_history: false,
            has_newer_history: false,
            transcript_loaded: true,
            turn_changes: Vec::new(),
            has_unread_changes: false,
            parent_thread_id: None,
            delegation_request_id: None,
            delegation_phase: None,
            permission_mode: None,
        });
        store.active_thread_id = Some("thr-wo183-r1-ann".into());

        let cache = TranscriptTextViewCache::default();
        cache.set_transcript_revision(store.transcript_revision);
        let thread = store.active_display_thread().unwrap();
        assert_eq!(cache.confirmed_transcript_diff_count(thread), 0);
        assert!(!cache.has_user_message_slash(thread));
        assert_eq!(cache.index_rebuild_count(), 1);

        // Steady-state calls remain O(1).
        for _ in 0..10 {
            cache.set_transcript_revision(store.transcript_revision);
            assert_eq!(cache.confirmed_transcript_diff_count(thread), 0);
            assert!(!cache.has_user_message_slash(thread));
        }
        assert_eq!(cache.index_rebuild_count(), 1);

        // 1) Upsert `t-mid-diff` at `len - 6` (Running -> Succeeded with confirmed Diff),
        //    preserving `transcript.len()` and `updated_at_ms`.
        let _ = store.apply_transcript_item_upserted(
            "thr-wo183-r1-ann",
            SequencedTranscriptItem {
                item_seq: (total_len - 5) as i64,
                item: TranscriptItem::tool_call(ToolCallRecord {
                    id: "t-mid-diff".into(),
                    category: ToolCategory::Edit,
                    tool_name: "edit_file".into(),
                    summary: "修改中段文件".into(),
                    status: ToolStatus::Succeeded,
                    line_count: Some(8),
                    duration_ms: Some(12),
                    payload: ToolPayload::Diff {
                        files: vec![UnifiedDiffFile {
                            path: "src/mid_confirmed.rs".into(),
                            additions: 5,
                            deletions: 2,
                            confirmed: true,
                            hunks: Vec::new(),
                        }],
                    },
                    expanded: false,
                }),
            },
        );
        cache.set_transcript_revision(store.transcript_revision);
        let thread = store.active_display_thread().unwrap();
        assert_eq!(
            cache.confirmed_transcript_diff_count(thread),
            1,
            "confirmed_transcript_diff_count must invalidate via transcript_revision on len-6 Diff completion"
        );
        assert_eq!(cache.index_rebuild_count(), 2);

        // 2) Equal-length in-place edit on historical UserMessage at index 30 (`foo_bar` -> `/helper`)
        //    + `bump_transcript_revision()`.
        if let TranscriptItem::UserMessage { content, .. } = &mut store.threads[0].transcript[30] {
            let before_len = content.len();
            *content = content.replace("foo_bar", "/helper");
            assert_eq!(content.len(), before_len);
        }
        store.bump_transcript_revision();
        cache.set_transcript_revision(store.transcript_revision);
        let thread = store.active_display_thread().unwrap();
        assert!(
            cache.has_user_message_slash(thread),
            "equal-length historical UserMessage edit must invalidate TranscriptIndexFingerprint"
        );
        assert_eq!(cache.index_rebuild_count(), 3);

        // Steady-state resumes O(1) hit immediately.
        assert!(cache.has_user_message_slash(thread));
        assert_eq!(cache.index_rebuild_count(), 3);
    }

    #[test]
    fn wo184_text_view_multi_match_amber_highlights_active_priority_and_clear_on_close() {
        use std::sync::{Arc, Mutex};
        use crate::thread::find_bar::ThreadFindState;

        let verified = Arc::new(Mutex::new(false));
        let verified_flag = Arc::clone(&verified);

        gpui_platform::headless().run(move |cx| {
            gpui_component::init(cx);
            let theme = GpuiTheme::new(ThemeMode::Dark, FontConfig::detect(cx));
            let mut cache = TranscriptTextViewCache::default();

            let mut store = workbench_core::model::WorkbenchStore::empty_state();
            let mut items = Vec::with_capacity(900);
            for turn in 0..300usize {
                let u_text = if turn == 0 {
                    "GPUI 第一问与 gpui 再问".to_string()
                } else {
                    format!("第 {turn} 轮 GPUI 提问")
                };
                let a_text = if turn == 0 {
                    "GPUI 渲染 GPUI 管线 gpui 校验".to_string()
                } else {
                    format!("第 {turn} 轮 GPUI 回复")
                };
                items.push(TranscriptItem::user(format!("u-{turn}"), u_text, "10:00"));
                items.push(TranscriptItem::system_notice(
                    format!("n-{turn}"),
                    format!("步骤 {turn}"),
                    "10:00",
                ));
                items.push(TranscriptItem::assistant(
                    format!("a-{turn}"),
                    a_text,
                    "10:01",
                    false,
                ));
            }
            let thread = sample_thread("thr-wo184-hl", items);
            store.threads.push(thread);
            store.active_thread_id = Some("thr-wo184-hl".into());
            let active_thread = store.active_display_thread().unwrap();

            // Mount ONLY 2 visible items (`u-0`, `a-0`); 898 offscreen items stay unmounted.
            if let TranscriptItem::UserMessage { id, content, .. } = &active_thread.transcript[0] {
                let _ = cache.ensure_user_message(&active_thread.id, id, content, cx);
            }
            if let TranscriptItem::AssistantMessage {
                id,
                content,
                is_streaming,
                ..
            } = &active_thread.transcript[2]
            {
                let _ = cache.ensure_message(&active_thread.id, id, content, *is_streaming, 0, cx);
            }
            assert_eq!(cache.len(), 2);

            let mut find = ThreadFindState::default();
            find.open_for_thread("thr-wo184-hl", None);
            find.set_query("GPUI".into());
            assert!(find.ensure_synced(&store, None));
            // u-0 has 2 hits (indices 0, 1); a-0 has 3 hits (indices 2, 3, 4).
            assert_eq!(find.matches()[2].item_id, "a-0");
            assert_eq!(find.matches()[3].item_id, "a-0");
            assert_eq!(find.matches()[4].item_id, "a-0");

            // Focus the 2nd match inside `a-0` (global match index 3).
            find.active_index = Some(3);
            let known_skills = BTreeSet::new();
            cache.sync_range_highlights_with_skills_and_find(
                active_thread,
                &[],
                None,
                None,
                find.as_highlights().as_ref(),
                &known_skills,
                &theme,
                cx,
            );
            assert_eq!(
                cache.len(),
                2,
                "O(visible) highlight sync must NEVER mount offscreen entries"
            );

            // `a-0` must have 2 ordinary matches (`kind = 6`) followed by the active match (`kind = 7`) LAST.
            let a0_sig = &cache.get("a-0").unwrap().applied_highlight_sig;
            assert_eq!(a0_sig.len(), 3);
            assert_eq!(a0_sig[0].2, 6, "first non-active match uses soft amber (kind=6)");
            assert_eq!(a0_sig[1].2, 6, "second non-active match uses soft amber (kind=6)");
            assert_eq!(a0_sig[2].2, 7, "active match paints last with bright amber (kind=7)");
            assert_eq!(
                a0_sig[2].0..a0_sig[2].1,
                find.matches()[3].byte_range,
                "active highlight byte range must match global index 3"
            );

            // `u-0` must have 2 ordinary matches (`kind = 6`) and no active match.
            let u0_sig = &cache.get("u-0").unwrap().applied_highlight_sig;
            assert_eq!(u0_sig.len(), 2);
            assert!(u0_sig.iter().all(|s| s.2 == 6));

            // Step to the 3rd match inside `a-0` (global index 4) -> active priority shifts cleanly.
            find.step(1);
            assert_eq!(find.active_index, Some(4));
            cache.sync_range_highlights_with_skills_and_find(
                active_thread,
                &[],
                None,
                None,
                find.as_highlights().as_ref(),
                &known_skills,
                &theme,
                cx,
            );
            let a0_sig_next = &cache.get("a-0").unwrap().applied_highlight_sig;
            assert_eq!(a0_sig_next.len(), 3);
            assert_eq!(a0_sig_next[2].2, 7);
            assert_eq!(a0_sig_next[2].0..a0_sig_next[2].1, find.matches()[4].byte_range);

            // Closing the find bar clears all highlights immediately on mounted TextViews.
            let _ = find.close();
            assert!(find.as_highlights().is_none());
            cache.sync_range_highlights_with_skills_and_find(
                active_thread,
                &[],
                None,
                None,
                find.as_highlights().as_ref(),
                &known_skills,
                &theme,
                cx,
            );
            assert!(cache.get("a-0").unwrap().applied_highlight_sig.is_empty());
            assert!(cache.get("u-0").unwrap().applied_highlight_sig.is_empty());

            *verified_flag.lock().unwrap() = true;
            cx.quit();
        });

        assert!(*verified.lock().unwrap(), "headless GPUI highlight test must complete");
    }
}
