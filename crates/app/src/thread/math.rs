//! Pure-Rust LaTeX math parsing, 2x HiDPI rasterization (`latex-rust` + STIX Two Math),
//! bounded LRU `RenderImage` caching (`WO-147`), and native `gpui-base` `MarkdownExtensions`
//! plugins for display (`$$...$$` / `\[...\]`) and inline (`$...$` / `\(...\)`) formulas (`WO-161`).
//!
//! Architecture highlights:
//! - Zero-overhead fast path: [`may_contain_latex_math`] exits immediately on plain prose so
//!   ordinary messages retain untouched `TextViewState` rendering and `WO-050` annotation flows.
//! - Strict Pandoc / KaTeX delimiter rules + fenced/inline code skipping prevent false positives
//!   on currency (`$100`, `$50 - $80`, `$100-$200`) and environment variables (`$env:PATH`,
//!   `$P4D_CLI_PATH`, `$HOME`).
//! - Lossless bidirectional byte-offset normalization ([`normalize_latex_markdown`]) lets
//!   `\[...\]`, `\(...\)`, single-line `$$...$$`, and prose mixing stray `$` with valid formulas
//!   render natively inside a single `TextView` without breaking `WO-050` range highlights,
//!   cross-formula selection, GFM tables, lists, headings, or live streaming.
//! - 2x HiDPI `latex-rust` rasterization swaps RGBA -> BGRA to match GPUI's `RenderImage`
//!   contract, exposes exact TeX baseline heights for `InlineElement::with_baseline`, and caps
//!   both per-formula texture dimensions and LRU cache occupancy (128 entries + GPU atlas drops).

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{
    App, ClipboardItem, ElementId, Hsla, InteractiveElement, IntoElement, MouseButton, ObjectFit,
    ParentElement, RenderImage, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    StyledImage as _, WeakEntity, Window, div, img, prelude::FluentBuilder as _, px, svg,
    swap_rgba_pa_to_bgra,
};
use gpui_base::{
    GlobalState, Scrollbar, ScrollbarHandle as _, ScrollbarMode, text::markdown_ast as mdast,
};
use gpui_component::text::{
    InlineElement, InlineRenderContext, MarkdownExtensions, MarkdownNode, MarkdownParseContext,
    MarkdownPlugin,
};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use latex_rust::{
    Color as LatexColor, Dim, Error as LatexError, FontError as LatexFontError, MathFont,
    MathStyle, PngBackground, PngOptions, SvgOptions, layout_with_em_size_pt,
    parse as parse_latex_ast, render_png, render_svg_with_metrics,
};
use resvg::{tiny_skia, usvg};

use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::{rich_markdown, table};

/// Stable custom block name registered with `gpui-base`'s `MarkdownExtensions` for display math.
pub const WORKBENCH_DISPLAY_MATH_BLOCK_NAME: &str = "workbench-display-math";

/// Stable custom inline name registered with `gpui-base`'s `MarkdownExtensions` for inline math.
pub const WORKBENCH_INLINE_MATH_NAME: &str = "workbench-inline-math";

/// Constant parser revision so rebuilding per-frame render closures never forces a document reparse.
pub const WORKBENCH_MATH_PARSER_REVISION: u64 = 161;

/// Combined parser revision when both table and math extensions are attached to the same `TextView`.
pub const WORKBENCH_TABLE_AND_MATH_PARSER_REVISION: u64 =
    (table::WORKBENCH_TABLE_PARSER_REVISION << 16) | WORKBENCH_MATH_PARSER_REVISION;

/// Default maximum number of cached rasterized formula bitmaps (`WO-147` memory bound).
pub const DEFAULT_MATH_CACHE_CAPACITY: usize = 128;

/// HiDPI rasterization multiplier (`144 DPI = 72 * 2`, displayed at `px(w / 2.0) x px(h / 2.0)`).
pub const MATH_HIDPI_SCALE: f32 = 2.0;

const MATH_RENDER_DPI: i64 = 144;
const FORMULA_PAD_DEV_PX: u32 = 2;
const INLINE_OPTICAL_SCALE: f32 = 1.06;
const DISPLAY_OPTICAL_SCALE: f32 = 1.18;
const MAX_FORMULA_SOURCE_BYTES: usize = 8 * 1024;
const MAX_FORMULA_TEXTURE_WIDTH_PX: f32 = 4096.0;
const MAX_FORMULA_TEXTURE_HEIGHT_PX: f32 = 2048.0;
const MAX_FORMULA_TEXTURE_PIXELS: f32 = 4_000_000.0;
const MAX_PENDING_GPU_DROPS: usize = 64;

/// Optical scale factor for system CJK `<text>` glyphs inside STIX Two Math layout so
/// ideographs align harmoniously in weight and visual cap height with STIX math symbols.
const CJK_TEXT_OPTICAL_SCALE: f32 = 0.88;
/// Symmetrical horizontal side-bearing padding (in em) split evenly around each CJK box.
const CJK_PLACEHOLDER_SIDE_PAD_EM: f32 = 0.04;
/// Minimum placeholder width (in em) so `latex-rust` always lays out a positive-width box.
const CJK_PLACEHOLDER_MIN_WIDTH_EM: f32 = 0.25;
/// `latex-rust` 4.0.2 `\colorbox` pads its inner box by `3 mu = 1/6 em` on every side (`pad_box`).
/// Pairing `inner height = 12 mu` and `inner depth = 0` yields total height `15 mu = 5/6 em`
/// above the baseline and `3 mu = 1/6 em` below, so `H + D = 18 mu = 1.0 em` exactly and
/// `H / (H + D) = 5/6` at every TeX math style (`Display`, `Text`, `Script`, `ScriptScript`).
const CJK_COLORBOX_PAD_EM: f32 = 1.0 / 6.0;
const CJK_PLACEHOLDER_ASCENT_RATIO: f32 = 5.0 / 6.0;
const MAX_CJK_REWRITE_DEPTH: usize = 64;

/// Whether a math span is inline (`$...$` / `\(...\)`) or display (`$$...$$` / `\[...\]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathKind {
    Inline,
    Display,
}

/// Exact UTF-8 byte span of one validated LaTeX formula inside a Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MathSpan {
    /// Byte range in the original Markdown source, including delimiters.
    pub range: Range<usize>,
    /// Inline vs display math mode.
    pub kind: MathKind,
    /// Trimmed inner LaTeX expression without outer delimiters.
    pub latex: String,
}

/// Partitioned Markdown segment produced by [`parse_latex_segments`].
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathSegment {
    /// Ordinary Markdown prose, code, currency, environment variables, or unclosed math text.
    Text(String),
    /// Validated inline LaTeX formula (`$...$` or `\(...\)`).
    Inline { latex: String, raw: String },
    /// Validated display LaTeX formula (`$$...$$` or `\[...\]`).
    Display { latex: String, raw: String },
}

/// Byte-offset edit record produced by [`normalize_latex_markdown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MathDisplayReplacement {
    pub raw_start: usize,
    pub raw_end: usize,
    pub display_start: usize,
    pub display_end: usize,
}

/// Lossless normalized Markdown representation for `TextViewState` with exact bidirectional
/// byte-offset mapping back to the raw source (`WO-050` selection & range highlights).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedMathMarkdown {
    pub display: String,
    pub replacements: Vec<MathDisplayReplacement>,
}

impl NormalizedMathMarkdown {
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

/// Zero-allocation fast-path check for whether `text` might contain LaTeX math delimiters
/// (`$`, `\(`, or `\[`). When `false`, callers skip all math parsing and plugin attachment.
pub fn may_contain_latex_math(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'$' => return true,
            b'\\' => {
                if matches!(bytes.get(i + 1), Some(b'(' | b'[')) {
                    return true;
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Strips optional leading blockquote markers (`>`) and up to 3 ASCII spaces at line start
/// to test for fenced code block delimiters (`` ``` `` or `~~~`).
fn strip_line_fence_prefix(line: &str) -> Option<&str> {
    let mut rest = line;
    loop {
        let bytes = rest.as_bytes();
        let spaces = bytes.iter().take(3).take_while(|&&b| b == b' ').count();
        let after_spaces = &rest[spaces..];
        if let Some(after_gt) = after_spaces.strip_prefix('>') {
            rest = after_gt.strip_prefix(' ').unwrap_or(after_gt);
            continue;
        }
        if spaces == 3 && after_spaces.starts_with(' ') {
            // 4+ leading spaces is an indented code line, not a fence.
            return None;
        }
        return Some(after_spaces);
    }
}

/// Parses a CommonMark fenced code opener (` ``` ` or `~~~`, length >= 3) at line start.
fn parse_code_fence_open(line: &str) -> Option<(u8, usize)> {
    let rest = strip_line_fence_prefix(line)?;
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == first).count();
    if len < 3 {
        return None;
    }
    // CommonMark: backtick fence info string cannot contain backticks.
    if first == b'`' && bytes[len..].contains(&b'`') {
        return None;
    }
    Some((first, len))
}

/// Checks whether `line` closes an active fenced code block of `(fence_char, open_len)`.
fn is_code_fence_close(line: &str, fence_char: u8, open_len: usize) -> bool {
    let Some(rest) = strip_line_fence_prefix(line) else {
        return false;
    };
    let bytes = rest.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == fence_char).count();
    if len < open_len {
        return false;
    }
    bytes[len..].iter().all(|&b| matches!(b, b' ' | b'\t' | b'\r'))
}

/// Returns the end byte index of the line starting at `line_start` (excluding `\r`/`\n`),
/// and the start byte index of the following line (or `bytes.len()`).
fn line_bounds_from(bytes: &[u8], line_start: usize) -> (usize, usize) {
    let mut i = line_start;
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    let content_end = if i > line_start && bytes[i - 1] == b'\r' {
        i - 1
    } else {
        i
    };
    let next_start = if i < bytes.len() { i + 1 } else { i };
    (content_end, next_start)
}

/// Checks whether a blank line begins at byte index `pos` (where `bytes[pos] == b'\n'`).
fn is_blank_line_break(bytes: &[u8], nl_pos: usize) -> bool {
    let mut j = nl_pos + 1;
    while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\r') {
        j += 1;
    }
    j < bytes.len() && bytes[j] == b'\n'
}

/// Finds the end byte offset (exclusive) of a CommonMark inline code span opened by `ticks`
/// backticks whose content starts at `content_start`. Returns `None` if unclosed before a
/// blank line, fenced code block, or EOF.
fn find_inline_code_end(text: &str, content_start: usize, ticks: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if is_blank_line_break(bytes, i) {
                return None;
            }
            let next_line = i + 1;
            let (line_end, _) = line_bounds_from(bytes, next_line);
            if parse_code_fence_open(&text[next_line..line_end]).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                return Some(i + run);
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

/// Finds the closing `\]` of a `\[...\]` display block starting at `content_start`, respecting
/// `\\` escapes (such as LaTeX matrix row breaks `\\`) and refusing to cross fenced code openers.
/// Returns `Some((inner_end, full_end))`.
fn find_bracket_display_math_close(text: &str, content_start: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let next_line = i + 1;
            let (line_end, _) = line_bounds_from(bytes, next_line);
            if parse_code_fence_open(&text[next_line..line_end]).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b']' {
                // Reject escaped Markdown link syntax `\[label\](url)`.
                if bytes.get(i + 2) == Some(&b'(') {
                    return None;
                }
                return Some((i, i + 2));
            }
            // Consume `\\` (and other two-byte escapes) atomically so `\\]` does not close.
            if next == b'\\' {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Finds the closing `\)` of a `\(...\)` inline formula starting at `content_start`.
/// Inline math never crosses blank lines or fenced code openers.
/// Returns `Some((inner_end, full_end))`.
fn find_paren_inline_math_close(text: &str, content_start: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if is_blank_line_break(bytes, i) {
                return None;
            }
            let next_line = i + 1;
            let (line_end, _) = line_bounds_from(bytes, next_line);
            if parse_code_fence_open(&text[next_line..line_end]).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b')' {
                return Some((i, i + 2));
            }
            if next == b'\\' {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Finds the closing `$$` of a `$$...$$` display formula starting at `content_start`.
/// Respects `\\` and `\$` escapes, ignores `$$$`, and never swallows a fenced code opener.
/// Returns `Some((inner_end, full_end))`.
fn find_double_dollar_display_close(text: &str, content_start: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let next_line = i + 1;
            let (line_end, _) = line_bounds_from(bytes, next_line);
            if parse_code_fence_open(&text[next_line..line_end]).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if matches!(bytes[i + 1], b'\\' | b'$') {
                i += 2;
                continue;
            }
        }
        if bytes[i] == b'$' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'$').count();
            if run == 2 {
                return Some((i, i + 2));
            }
            i += run;
            continue;
        }
        i += 1;
    }
    None
}

fn is_ascii_math_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// Heuristic filter rejecting shell / PowerShell environment variables (`$env:PATH`,
/// `$P4D_CLI_PATH`, `$HOME/$USER`) and currency ranges (`$100-$200`, `$50 - $80`) that
/// could otherwise form an accidental pair of `$` signs on the same line.
fn looks_like_currency_or_env_var(inner: &str, after_close: Option<char>) -> bool {
    let lower_prefix_env = inner
        .as_bytes()
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"env:"));
    if lower_prefix_env {
        return true;
    }

    if let Some(next_ch) = after_close {
        // Pandoc / KaTeX standard closing rule: closing `$` cannot be followed by an ASCII digit.
        if next_ch.is_ascii_digit() {
            return true;
        }

        // Guard adjacent shell/env variables such as `$HOME/$USER`, `$P4D_CLI_PATH:$HOME`,
        // `$env:PATH;$env:TEMP`, or `$FOO-$BAR` where closing `$` immediately precedes a var name.
        if next_ch.is_ascii_alphabetic() || next_ch == '_' {
            if inner.contains(':') {
                return true;
            }
            if inner
                .as_bytes()
                .last()
                .is_some_and(|&b| matches!(b, b'/' | b'\\' | b':' | b';' | b',' | b'-' | b'('))
            {
                return true;
            }
            let ident_prefix_len = inner
                .bytes()
                .take_while(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                .count();
            if ident_prefix_len >= 3
                && inner
                    .as_bytes()
                    .first()
                    .is_some_and(|&b| b.is_ascii_uppercase() || b == b'_')
            {
                return true;
            }
        }
    }

    false
}

/// Validates Pandoc / KaTeX boundary rules on a candidate inline `$...$` span covering
/// `open_pos..close_end` inside `text` (where `bytes[open_pos] == b'$'` and
/// `bytes[close_end - 1] == b'$'`).
fn is_valid_inline_dollar_bounds(text: &str, open_pos: usize, close_end: usize) -> bool {
    let bytes = text.as_bytes();
    if close_end <= open_pos + 2 || close_end > bytes.len() {
        return false;
    }
    if bytes[open_pos] != b'$' || bytes[close_end - 1] != b'$' {
        return false;
    }
    // Reject trailing currency opening such as `100$ - 200$`.
    if open_pos > 0 && bytes[open_pos - 1].is_ascii_digit() {
        return false;
    }
    let inner = &text[open_pos + 1..close_end - 1];
    if inner.is_empty() {
        return false;
    }
    let inner_bytes = inner.as_bytes();
    // Standard Pandoc / KaTeX rules: no whitespace right after opening `$` or right before closing `$`.
    if is_ascii_math_ws(inner_bytes[0]) || is_ascii_math_ws(inner_bytes[inner_bytes.len() - 1]) {
        return false;
    }
    let after_close = text[close_end..].chars().next();
    if looks_like_currency_or_env_var(inner, after_close) {
        return false;
    }
    true
}

/// Scans forward from `open_pos` (a single unescaped `$`) for its matching closing `$` under
/// strict Pandoc / KaTeX inline math rules.
///
/// Key invariant: unescaped `$` is illegal inside inline math, so if the first unescaped `$`
/// encountered fails the closing boundary check (e.g. `"花费 $100，角度为 $\Delta\theta$"`),
/// this opening `$` immediately fails as literal prose so the outer scanner can move on and
/// still parse `$\Delta\theta$` cleanly.
fn find_inline_dollar_close(text: &str, open_pos: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if open_pos > 0 && bytes[open_pos - 1].is_ascii_digit() {
        return None;
    }
    let content_start = open_pos + 1;
    let first = *bytes.get(content_start)?;
    if is_ascii_math_ws(first) || first == b'$' {
        return None;
    }

    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            if is_blank_line_break(bytes, i) {
                return None;
            }
            let next_line = i + 1;
            let (line_end, _) = line_bounds_from(bytes, next_line);
            if parse_code_fence_open(&text[next_line..line_end]).is_some() {
                return None;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if matches!(bytes[i + 1], b'\\' | b'$') {
                i += 2;
                continue;
            }
        }
        if bytes[i] == b'$' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'$').count();
            if run != 1 {
                return None;
            }
            let close_end = i + 1;
            if is_valid_inline_dollar_bounds(text, open_pos, close_end) {
                return Some((i, close_end));
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Scans `text` and returns all validated LaTeX math spans (`$...$`, `\(...\)`, `$$...$$`,
/// `\[...\]`) in source order, skipping fenced code blocks, inline code spans, currency
/// amounts, environment variables, and unclosed streaming fragments.
pub fn scan_latex_math_spans(text: &str) -> Vec<MathSpan> {
    if !may_contain_latex_math(text) {
        return Vec::new();
    }

    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut active_fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        if at_line_start {
            let (line_end, next_line) = line_bounds_from(bytes, i);
            let line = &text[i..line_end];
            if let Some((fence_char, fence_len)) = active_fence {
                if is_code_fence_close(line, fence_char, fence_len) {
                    active_fence = None;
                }
                i = next_line;
                at_line_start = true;
                continue;
            }
            if let Some(fence) = parse_code_fence_open(line) {
                active_fence = Some(fence);
                i = next_line;
                at_line_start = true;
                continue;
            }
            at_line_start = false;
        }

        let b = bytes[i];
        if b == b'\n' {
            i += 1;
            at_line_start = true;
            continue;
        }

        // Skip inline code spans (`...`, ``...``, ...).
        if b == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if let Some(code_end) = find_inline_code_end(text, i + ticks, ticks) {
                at_line_start = code_end > 0 && bytes[code_end - 1] == b'\n';
                i = code_end;
            } else {
                i += ticks;
            }
            continue;
        }

        // Backslash constructs: `\[...\]`, `\(...\)`, and `\\` / `\$` escapes.
        if b == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' | b'$' => {
                    i += 2;
                    continue;
                }
                b'[' => {
                    if let Some((inner_end, full_end)) = find_bracket_display_math_close(text, i + 2)
                    {
                        let trimmed = extract_display_latex(text, i, i + 2, inner_end);
                        if !trimmed.is_empty() {
                            spans.push(MathSpan {
                                range: i..full_end,
                                kind: MathKind::Display,
                                latex: trimmed,
                            });
                            i = full_end;
                            continue;
                        }
                    }
                    i += 2;
                    continue;
                }
                b'(' => {
                    if let Some((inner_end, full_end)) = find_paren_inline_math_close(text, i + 2) {
                        let trimmed = text[i + 2..inner_end].trim();
                        if !trimmed.is_empty() {
                            spans.push(MathSpan {
                                range: i..full_end,
                                kind: MathKind::Inline,
                                latex: trimmed.to_string(),
                            });
                            i = full_end;
                            continue;
                        }
                    }
                    i += 2;
                    continue;
                }
                _ => {
                    i += 1;
                    continue;
                }
            }
        }

        // Dollar delimiters: `$$...$$` (display) and `$...$` (inline).
        if b == b'$' {
            let run = bytes[i..].iter().take_while(|&&c| c == b'$').count();
            if run == 2 {
                if let Some((inner_end, full_end)) = find_double_dollar_display_close(text, i + 2) {
                    let trimmed = extract_display_latex(text, i, i + 2, inner_end);
                    if !trimmed.is_empty() {
                        spans.push(MathSpan {
                            range: i..full_end,
                            kind: MathKind::Display,
                            latex: trimmed,
                        });
                        i = full_end;
                        continue;
                    }
                }
                i += 2;
                continue;
            }
            if run == 1 {
                if let Some((inner_end, full_end)) = find_inline_dollar_close(text, i) {
                    let trimmed = text[i + 1..inner_end].trim();
                    if !trimmed.is_empty() {
                        spans.push(MathSpan {
                            range: i..full_end,
                            kind: MathKind::Inline,
                            latex: trimmed.to_string(),
                        });
                        i = full_end;
                        continue;
                    }
                }
                i += 1;
                continue;
            }
            // 3+ consecutive `$` (e.g. `$$$`): treat verbatim as plain text.
            i += run;
            continue;
        }

        i += 1;
    }

    spans
}

/// Splits Markdown text into alternating [`MathSegment::Text`], [`MathSegment::Inline`], and
/// [`MathSegment::Display`] pieces using strict Pandoc / KaTeX rules.
#[allow(dead_code)]
pub fn parse_latex_segments(text: &str) -> Vec<MathSegment> {
    if text.is_empty() {
        return Vec::new();
    }
    let spans = scan_latex_math_spans(text);
    if spans.is_empty() {
        return vec![MathSegment::Text(text.to_string())];
    }

    let mut out = Vec::with_capacity(spans.len() * 2 + 1);
    let mut cursor = 0usize;
    for span in spans {
        if span.range.start > cursor {
            out.push(MathSegment::Text(text[cursor..span.range.start].to_string()));
        }
        let raw = text[span.range.clone()].to_string();
        match span.kind {
            MathKind::Inline => out.push(MathSegment::Inline {
                latex: span.latex,
                raw,
            }),
            MathKind::Display => out.push(MathSegment::Display {
                latex: span.latex,
                raw,
            }),
        }
        cursor = span.range.end;
    }
    if cursor < text.len() {
        out.push(MathSegment::Text(text[cursor..].to_string()));
    }
    out
}

/// Strips leading blockquote markers (`>`) and leading horizontal whitespace while preserving
/// trailing spaces (needed when checking list markers such as `"- "` right before a formula).
fn strip_leading_blockquote_and_ws(line: &str) -> &str {
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(after_gt) = trimmed.strip_prefix('>') {
            rest = after_gt;
        } else {
            return trimmed;
        }
    }
}

/// Strips leading blockquote markers (`>`) and surrounding horizontal whitespace from a line.
fn strip_blockquote_and_ws(line: &str) -> &str {
    strip_leading_blockquote_and_ws(line).trim_end_matches([' ', '\t', '\r'])
}

/// Strips at most `max_depth` leading blockquote `>` prefixes from a continuation line without
/// consuming a `>` comparison operator that belongs to the LaTeX expression itself.
fn strip_up_to_blockquote_depth(line: &str, max_depth: usize) -> &str {
    let mut rest = line.trim_end_matches([' ', '\t', '\r']);
    for _ in 0..max_depth {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(after_gt) = trimmed.strip_prefix('>') {
            rest = after_gt.strip_prefix(' ').unwrap_or(after_gt);
        } else {
            break;
        }
    }
    rest
}

/// Extracts trimmed display-math LaTeX body, stripping continuation blockquote markers when a
/// multi-line `$$...$$` or `\[...\]` block lives inside a blockquote (`> `).
fn extract_display_latex(raw: &str, open_pos: usize, inner_start: usize, inner_end: usize) -> String {
    let inner = &raw[inner_start..inner_end];
    let bq = line_blockquote_prefix(raw, open_pos);
    if bq.is_empty() || !inner.contains('\n') {
        return inner.trim().to_string();
    }
    let depth = bq.bytes().filter(|&b| b == b'>').count();
    let cleaned: Vec<&str> = inner
        .split('\n')
        .map(|line| strip_up_to_blockquote_depth(line, depth))
        .collect();
    cleaned.join("\n").trim().to_string()
}

/// Checks whether a display math span at `range` is already a standalone multi-line `$$\n...\n$$`
/// block (including blockquote-prefixed `> $$\n> ...\n> $$`) cleanly separated from surrounding
/// blocks so `markdown-rs` parses it as `mdast::Node::Math` without any normalization edit.
fn is_already_standalone_multiline_display_math(raw: &str, range: &Range<usize>) -> bool {
    let slice = &raw[range.clone()];
    if !(slice.starts_with("$$\n") || slice.starts_with("$$\r\n")) {
        return false;
    }
    let Some(last_line) = slice.rsplit('\n').next() else {
        return false;
    };
    let last_clean = strip_blockquote_and_ws(last_line);
    if !(last_clean.len() >= 2 && last_clean.bytes().all(|b| b == b'$')) {
        return false;
    }
    let bq = line_blockquote_prefix(raw, range.start);
    let before = &raw[..range.start];
    let after = &raw[range.end..];
    let before_ok = if bq.is_empty() {
        before.is_empty() || before.ends_with('\n')
    } else {
        let line_start = range.start - bq.len();
        line_start == 0 || raw.as_bytes()[line_start - 1] == b'\n'
    };
    let after_ok = after.is_empty()
        || after.starts_with('\n')
        || after.starts_with("\r\n")
        || after
            .split('\n')
            .next()
            .is_some_and(|tail| tail.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r')));
    before_ok && after_ok
}

fn contains_unescaped_pipe(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            return true;
        }
        i += 1;
    }
    false
}

fn starts_with_list_item_marker(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if matches!(first, b'-' | b'*' | b'+') {
        return bytes.get(1).is_some_and(|&b| matches!(b, b' ' | b'\t'));
    }
    let digits = bytes.iter().take_while(|&&b| b.is_ascii_digit()).count();
    (1..=9).contains(&digits)
        && bytes.get(digits).is_some_and(|&b| matches!(b, b'.' | b')'))
        && bytes
            .get(digits + 1)
            .is_some_and(|&b| matches!(b, b' ' | b'\t'))
}

/// Returns `true` when `span` opens inside a GFM table row (unescaped `|` outside the formula on
/// the same line) or inline on a Markdown list-item line (`- `, `* `, `+ `, `1. `, etc.), where
/// injecting `\n\n` would fracture the enclosing table or list container (`WO-161` P1-2).
fn is_inline_container_display_math(raw: &str, span: &MathSpan) -> bool {
    let bytes = raw.as_bytes();
    let line_start = raw[..span.range.start].rfind('\n').map_or(0, |nl| nl + 1);
    let (line_end, _) = line_bounds_from(bytes, line_start);

    let prefix_before_span = &raw[line_start..span.range.start];
    let suffix_after_span = if span.range.end <= line_end {
        &raw[span.range.end..line_end]
    } else {
        ""
    };

    if contains_unescaped_pipe(prefix_before_span) || contains_unescaped_pipe(suffix_after_span) {
        return true;
    }

    let trimmed_prefix = strip_leading_blockquote_and_ws(prefix_before_span);
    starts_with_list_item_marker(trimmed_prefix)
}

/// Checks whether replacing `span` with single-dollar `$<latex>$` passes
/// [`is_valid_inline_dollar_bounds`] in `raw`'s surrounding context (`WO-161` P1-3).
fn can_use_single_dollar_inline(raw: &str, span: &MathSpan) -> bool {
    if span.latex.is_empty()
        || span.latex.contains('$')
        || span.latex.contains('\n')
        || span.latex.contains('\r')
    {
        return false;
    }
    let bytes = raw.as_bytes();
    if span.range.start > 0 && bytes[span.range.start - 1].is_ascii_digit() {
        return false;
    }
    let inner_bytes = span.latex.as_bytes();
    if is_ascii_math_ws(inner_bytes[0]) || is_ascii_math_ws(inner_bytes[inner_bytes.len() - 1]) {
        return false;
    }
    let after_close = raw[span.range.end..].chars().next();
    if looks_like_currency_or_env_var(&span.latex, after_close) {
        return false;
    }
    true
}

/// Formats an explicit inline formula (`\(...\)` or single-line display math downgraded inside a
/// table/list container) for `markdown-rs` without letting single-dollar currency/env heuristics
/// reject it or corrupting unparseable LaTeX into literal `$...$` (`WO-161` P1-2 & P1-3).
fn format_normalized_inline_math(raw: &str, span: &MathSpan) -> Option<String> {
    if !is_parseable_latex(&span.latex) {
        return None;
    }
    if can_use_single_dollar_inline(raw, span) {
        return Some(format!("${}$", span.latex));
    }
    let single_line = if span.latex.contains(['\n', '\r']) {
        span.latex.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        span.latex.clone()
    };
    if single_line.is_empty() || single_line.contains("$$") {
        return None;
    }
    if single_line.starts_with('$') || single_line.ends_with('$') {
        Some(format!("$$ {single_line} $$"))
    } else {
        Some(format!("$${single_line}$$"))
    }
}

/// Extracts any leading blockquote prefix (e.g. `"> "`) on the line containing `offset`.
fn line_blockquote_prefix(raw: &str, offset: usize) -> &str {
    let line_start = raw[..offset].rfind('\n').map_or(0, |nl| nl + 1);
    let prefix_slice = &raw[line_start..offset];
    if prefix_slice
        .bytes()
        .all(|b| matches!(b, b'>' | b' ' | b'\t'))
        && prefix_slice.contains('>')
    {
        prefix_slice
    } else {
        ""
    }
}

/// Formats a display math span so `markdown-rs`'s `math_flow` construct deterministically parses
/// it into a top-level `mdast::Node::Math` block (preserving blockquote prefixes when present).
fn format_normalized_display_math(raw: &str, span: &MathSpan) -> String {
    let bq = line_blockquote_prefix(raw, span.range.start);
    let before = &raw[..span.range.start];
    let after = &raw[span.range.end..];

    let mut out = String::with_capacity(span.latex.len() + 16);
    if bq.is_empty() {
        if !before.is_empty() {
            if before.ends_with("\n\n") || before.ends_with("\r\n\r\n") {
                // Already separated by a blank line.
            } else if before.ends_with('\n') {
                out.push('\n');
            } else {
                out.push_str("\n\n");
            }
        }
        out.push_str("$$\n");
        out.push_str(&span.latex);
        out.push_str("\n$$");
        if !after.is_empty() {
            if after.starts_with("\n\n") || after.starts_with("\r\n\r\n") {
                // Already followed by a blank line.
            } else if after.starts_with('\n') || after.starts_with("\r\n") {
                out.push('\n');
            } else {
                out.push_str("\n\n");
            }
        }
    } else {
        // Inside a blockquote: keep every emitted line prefixed with the same blockquote prefix.
        out.push_str("$$\n");
        for line in span.latex.split('\n') {
            out.push_str(bq);
            out.push_str(line.strip_suffix('\r').unwrap_or(line));
            out.push('\n');
        }
        out.push_str(bq);
        out.push_str("$$");
        if !after.is_empty() && !after.starts_with('\n') && !after.starts_with("\r\n") {
            out.push('\n');
            out.push_str(bq);
        }
    }
    out
}

/// Normalizes `\[...\]`, `\(...\)`, single-line `$$...$$`, and stray unescaped literal `$`
/// characters outside code spans into canonical `markdown-rs` math syntax so a single `TextView`
/// renders all four LaTeX delimiter styles accurately without currency/env-var interference.
///
/// Returns `None` on the fast path when no edits are needed (plain prose, messages with no valid
/// math, or messages that already use clean `$...$` / multi-line `$$\n...\n$$` without stray `$`).
pub fn normalize_latex_markdown(raw: &str) -> Option<NormalizedMathMarkdown> {
    let spans = scan_latex_math_spans(raw);
    if spans.is_empty() {
        return None;
    }

    let bytes = raw.as_bytes();
    let mut display = String::with_capacity(raw.len() + spans.len() * 8);
    let mut replacements: Vec<MathDisplayReplacement> = Vec::new();
    let mut span_ix = 0usize;
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut active_fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        // Emit any validated math span starting right at `i`.
        if let Some(span) = spans.get(span_ix)
            && span.range.start == i
        {
            let replacement = match span.kind {
                MathKind::Display => {
                    if is_inline_container_display_math(raw, span) {
                        let raw_slice = &raw[span.range.clone()];
                        if raw_slice.contains('\n') || raw_slice.contains('\r') {
                            None
                        } else if raw_slice.starts_with("$$") && raw_slice.ends_with("$$") {
                            None
                        } else {
                            format_normalized_inline_math(raw, span)
                        }
                    } else if is_already_standalone_multiline_display_math(raw, &span.range) {
                        None
                    } else {
                        Some(format_normalized_display_math(raw, span))
                    }
                }
                MathKind::Inline => {
                    let raw_slice = &raw[span.range.clone()];
                    if raw_slice.starts_with('$') && raw_slice.ends_with('$') {
                        None
                    } else {
                        format_normalized_inline_math(raw, span)
                    }
                }
            };

            let display_start = display.len();
            if let Some(rep_text) = replacement {
                display.push_str(&rep_text);
                let display_end = display.len();
                if &raw[span.range.clone()] != rep_text.as_str() {
                    replacements.push(MathDisplayReplacement {
                        raw_start: span.range.start,
                        raw_end: span.range.end,
                        display_start,
                        display_end,
                    });
                }
            } else {
                display.push_str(&raw[span.range.clone()]);
            }

            at_line_start = span.range.end > 0 && bytes[span.range.end - 1] == b'\n';
            i = span.range.end;
            span_ix += 1;
            continue;
        }

        // Preserve fenced code blocks verbatim without escaping `$`.
        if at_line_start {
            let (line_end, next_line) = line_bounds_from(bytes, i);
            let line = &raw[i..line_end];
            if let Some((fence_char, fence_len)) = active_fence {
                if is_code_fence_close(line, fence_char, fence_len) {
                    active_fence = None;
                }
                display.push_str(&raw[i..next_line]);
                i = next_line;
                at_line_start = true;
                continue;
            }
            if let Some(fence) = parse_code_fence_open(line) {
                active_fence = Some(fence);
                display.push_str(&raw[i..next_line]);
                i = next_line;
                at_line_start = true;
                continue;
            }
            at_line_start = false;
        }

        let b = bytes[i];
        if b == b'\n' {
            display.push('\n');
            i += 1;
            at_line_start = true;
            continue;
        }

        // Preserve inline code spans verbatim without escaping `$`.
        if b == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            let end = find_inline_code_end(raw, i + ticks, ticks).unwrap_or(i + ticks);
            display.push_str(&raw[i..end]);
            at_line_start = end > 0 && bytes[end - 1] == b'\n';
            i = end;
            continue;
        }

        // Preserve existing `\\` and `\$` escapes verbatim.
        if b == b'\\' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'\\' | b'$') {
            display.push_str(&raw[i..i + 2]);
            i += 2;
            continue;
        }

        // Any remaining unescaped literal `$` outside code & outside valid math spans is escaped
        // to `\$` so `markdown-rs` never pairs a currency/env `$` with a valid formula later on
        // the same line (e.g. `"花费 $100，角度为 $\Delta\theta_{\text{CW}}$"`).
        if b == b'$' {
            let display_start = display.len();
            display.push_str("\\$");
            let display_end = display.len();
            replacements.push(MathDisplayReplacement {
                raw_start: i,
                raw_end: i + 1,
                display_start,
                display_end,
            });
            i += 1;
            continue;
        }

        // Copy full UTF-8 character cleanly.
        let ch = raw[i..].chars().next().expect("valid utf-8 char boundary");
        display.push(ch);
        i += ch.len_utf8();
    }

    if replacements.is_empty() {
        return None;
    }

    Some(NormalizedMathMarkdown {
        display,
        replacements,
    })
}

/// Returns `true` when a streaming delta may have closed a LaTeX math construct or changed
/// normalization boundaries, indicating the `TextViewState` should check [`normalize_latex_markdown`].
pub fn delta_may_affect_latex_math(delta: &str) -> bool {
    delta
        .as_bytes()
        .iter()
        .any(|&b| matches!(b, b'$' | b')' | b']' | b'\n'))
}

// ============================================================================
// Pure-Rust HiDPI Rasterization (`latex-rust` 4.0.2 + STIX Two Math) & LRU
// ============================================================================

/// Converts a GPUI [`Hsla`] foreground color to 8-bit sRGB `(r, g, b)`.
pub fn hsla_to_rgb8(color: Hsla) -> (u8, u8, u8) {
    let rgba = color.to_rgb();
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    (to_u8(rgba.r), to_u8(rgba.g), to_u8(rgba.b))
}

/// Formats an 8-bit sRGB triple as lowercase CSS hex (`#rrggbb`).
pub fn rgb8_to_hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

/// Quantizes a logical pixel font size to 0.5 px increments for stable cache keys.
fn quantize_font_size_half_px(font_size_px: f32) -> u16 {
    let clamped = if font_size_px.is_finite() {
        font_size_px.clamp(12.0, 48.0)
    } else {
        16.0
    };
    (clamped * 2.0).round() as u16
}

/// Bounded LRU cache key combining formula source, mode, theme ink color, and font size.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MathCacheKey {
    pub latex: String,
    pub display_mode: bool,
    pub fg_color_hex: String,
    pub font_size_half_px: u16,
}

impl MathCacheKey {
    pub fn new(latex: &str, display_mode: bool, fg_rgb: (u8, u8, u8), font_size_px: f32) -> Self {
        Self {
            latex: latex.trim().to_string(),
            display_mode,
            fg_color_hex: rgb8_to_hex(fg_rgb),
            font_size_half_px: quantize_font_size_half_px(font_size_px),
        }
    }
}

/// Rasterized 2x HiDPI math formula ready for synchronous GPUI painting via `gpui::img(...)`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct RenderedMathFormula {
    /// Processed BGRA image frame ready for zero-decode GPUI GPU upload.
    pub image: Arc<RenderImage>,
    /// Physical device pixel width (at 2x HiDPI).
    pub device_width: u32,
    /// Physical device pixel height (at 2x HiDPI).
    pub device_height: u32,
    /// Display width in logical DIP (`device_width / 2.0`).
    pub logical_width_px: f32,
    /// Display height in logical DIP (`device_height / 2.0`).
    pub logical_height_px: f32,
    /// Distance from top edge to TeX's mathematical baseline in logical DIP.
    pub logical_baseline_px: f32,
}

fn stix_math_font() -> Option<&'static MathFont> {
    static FONT: OnceLock<Option<MathFont>> = OnceLock::new();
    FONT.get_or_init(|| MathFont::stix_two_math().ok()).as_ref()
}

// ============================================================================
// Pure-Rust CJK / Non-STIX Hybrid SVG + `resvg` Pipeline (`WO-172`)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CjkTextStyle {
    bold: bool,
    italic: bool,
}

impl CjkTextStyle {
    const NORMAL: Self = Self {
        bold: false,
        italic: false,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaceholderAtomKind {
    Ord,
    Op { display_limits: bool },
}

#[derive(Debug, Clone)]
struct CjkPlaceholder {
    marker_hex: String,
    text: String,
    style: CjkTextStyle,
}

struct HybridMathSvg {
    svg: String,
    width_pt: f32,
    height_pt: f32,
    baseline_pt: f32,
    #[cfg_attr(not(test), allow(dead_code))]
    replaced_count: usize,
}

/// Returns `true` when `ch` is non-ASCII and absent from the embedded STIX Two Math font.
fn is_char_missing_from_stix(ch: char, font: &MathFont) -> bool {
    if ch.is_ascii() {
        return false;
    }
    font.glyph(ch).is_err()
}

/// Zero-allocation fast check for whether `latex` contains any character missing from STIX Two
/// Math (such as CJK ideographs or fullwidth punctuation). Pure ASCII exits on the first branch.
fn formula_has_non_stix_chars(latex: &str, font: &MathFont) -> bool {
    if latex.is_ascii() {
        return false;
    }
    latex.chars().any(|ch| is_char_missing_from_stix(ch, font))
}

/// Escapes text and attribute values for safe embedding inside SVG XML without injection.
fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn is_wide_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7FF
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6B
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFF
    )
}

fn estimate_cjk_text_width_em(text: &str, style: CjkTextStyle) -> f32 {
    let mut w = 0.0f32;
    for ch in text.chars() {
        if ch.is_whitespace() {
            w += 0.30;
        } else if is_wide_cjk_char(ch) {
            w += 1.00;
        } else if ch.is_ascii_uppercase() {
            w += 0.66;
        } else if matches!(ch, 'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';') {
            w += 0.32;
        } else {
            w += 0.56;
        }
    }
    let bold_factor = if style.bold { 1.04 } else { 1.0 };
    let italic_pad = if style.italic { 0.06 } else { 0.0 };
    (w * bold_factor * CJK_TEXT_OPTICAL_SCALE + italic_pad + CJK_PLACEHOLDER_SIDE_PAD_EM)
        .max(CJK_PLACEHOLDER_MIN_WIDTH_EM)
}

/// Measures the exact advance width (in math `em`) of `text` using the process-wide `usvg`
/// system CJK font database (zero font reload), falling back to script-aware estimation if needed.
fn measure_cjk_text_width_em(text: &str, style: CjkTextStyle) -> f32 {
    const PROBE_FONT_SIZE: f32 = 100.0;
    let family = escape_xml_text(rich_markdown::resolved_svg_cjk_font_family());
    let escaped = escape_xml_text(text);
    let weight_attr = if style.bold {
        r#" font-weight="700""#
    } else {
        ""
    };
    let style_attr = if style.italic {
        r#" font-style="italic""#
    } else {
        ""
    };
    let probe_svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="20000" height="200"><text x="0" y="150" font-family="{family}" font-size="{PROBE_FONT_SIZE}"{weight_attr}{style_attr} xml:space="preserve">{escaped}</text></svg>"#
    );
    let opts = rich_markdown::shared_hardened_usvg_options(72.0);
    let measured_px = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let tree = usvg::Tree::from_str(&probe_svg, &opts).ok()?;
        for node in tree.root().children() {
            if let usvg::Node::Text(text_node) = node {
                let w = text_node.bounding_box().width();
                if w.is_finite() && w > 0.0 {
                    return Some(w);
                }
            }
        }
        None
    }))
    .ok()
    .flatten();

    if let Some(w_px) = measured_px {
        let italic_pad = if style.italic { 0.06 } else { 0.0 };
        ((w_px / PROBE_FONT_SIZE) * CJK_TEXT_OPTICAL_SCALE
            + italic_pad
            + CJK_PLACEHOLDER_SIDE_PAD_EM)
            .max(CJK_PLACEHOLDER_MIN_WIDTH_EM)
    } else {
        estimate_cjk_text_width_em(text, style)
    }
}

struct MarkerColorAllocator {
    next_id: u32,
    avoid_rgb: (u8, u8, u8),
    source_lower: String,
}

impl MarkerColorAllocator {
    fn new(fg_rgb: (u8, u8, u8), raw_latex: &str) -> Self {
        Self {
            next_id: 1,
            avoid_rgb: fg_rgb,
            source_lower: raw_latex.to_ascii_lowercase(),
        }
    }

    fn alloc(&mut self) -> Result<(String, String), String> {
        while self.next_id <= 0xfe_fe {
            let id = self.next_id;
            self.next_id += 1;
            let r = 0xfeu8;
            let g = (((id >> 8) & 0xff) as u8).wrapping_add(1);
            let b = ((id & 0xff) as u8).wrapping_add(1);
            if g == 0 || b == 0 || (r, g, b) == self.avoid_rgb {
                continue;
            }
            let hex_bare = format!("{r:02x}{g:02x}{b:02x}");
            if self.source_lower.contains(&hex_bare) {
                continue;
            }
            let hex_css = format!("#{hex_bare}");
            return Ok((hex_bare, hex_css));
        }
        Err("too many CJK placeholder segments in formula".into())
    }
}

struct CjkRewriteContext<'a> {
    font: &'a MathFont,
    extra_missing: Option<char>,
    measure_with_font: bool,
    colors: MarkerColorAllocator,
    placeholders: Vec<CjkPlaceholder>,
}

impl CjkRewriteContext<'_> {
    fn is_missing(&self, ch: char) -> bool {
        if self.extra_missing == Some(ch) {
            return true;
        }
        is_char_missing_from_stix(ch, self.font)
    }

    fn has_missing(&self, s: &str) -> bool {
        s.chars().any(|ch| self.is_missing(ch))
    }

    fn emit_placeholder(
        &mut self,
        text: String,
        style: CjkTextStyle,
        atom_kind: PlaceholderAtomKind,
    ) -> Result<String, String> {
        let (hex_bare, hex_css) = self.colors.alloc()?;
        let width_em = if self.measure_with_font {
            measure_cjk_text_width_em(&text, style)
        } else {
            estimate_cjk_text_width_em(&text, style)
        };
        let raw_inner_w = width_em - 2.0 * CJK_COLORBOX_PAD_EM;
        let inner_w = if raw_inner_w.abs() < 0.00005 {
            0.0
        } else {
            raw_inner_w
        };
        self.placeholders.push(CjkPlaceholder {
            marker_hex: hex_css,
            text,
            style,
        });
        // Verified against `latex-rust` 4.0.2: `\colorbox[HTML]{rrggbb}{...}` emits a single
        // `<rect ... fill="#rrggbb"/>` whose inner `\hspace` + `\rule{0em}{12mu}` (strut) produce
        // zero `<path>` elements and exact dimensions `width = width_em`, `height = 15mu (5/6 em)`,
        // `depth = 3mu (1/6 em)`, automatically scaled by TeX script/fraction/size styles.
        let box_expr = format!(
            r"\colorbox[HTML]{{{hex_bare}}}{{\hspace{{{inner_w:.4}em}}\rule{{0em}}{{12mu}}}}"
        );
        Ok(match atom_kind {
            PlaceholderAtomKind::Ord => format!(r"\mathord{{{box_expr}}}"),
            PlaceholderAtomKind::Op {
                display_limits: false,
            } => format!(r"\mathop{{{box_expr}}}"),
            PlaceholderAtomKind::Op {
                display_limits: true,
            } => format!(r"\mathop{{{box_expr}}}\displaylimits "),
        })
    }
}

fn skip_ascii_ws(s: &str, mut i: usize) -> usize {
    let bytes = s.as_bytes();
    while i < bytes.len() && is_ascii_math_ws(bytes[i]) {
        i += 1;
    }
    i
}

/// Extracts the inner byte range `(body_start, body_end)` of a balanced `{...}` group whose
/// opening `{` sits at `open_brace`, respecting backslash escapes and `%` comments.
fn extract_braced_group(s: &str, open_brace: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_brace) != Some(&b'{') {
        return None;
    }
    let mut i = open_brace + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                if let Some(next_ch) = s[i..].chars().next() {
                    i += next_ch.len_utf8();
                }
            }
            b'%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open_brace + 1, i));
                }
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next()?;
                i += ch.len_utf8();
            }
        }
    }
    None
}

/// Scans inline math inside a `\text{...}` body starting at `start` (right after `$` or `\(`)
/// until its matching closing `$` or `\)` at brace depth 0.
fn scan_embedded_text_math(body: &str, start: usize, close_paren: bool) -> Option<(&str, usize)> {
    let bytes = body.as_bytes();
    let mut i = start;
    let mut brace_depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if close_paren && brace_depth == 0 && bytes.get(i + 1) == Some(&b')') {
                    return Some((&body[start..i], i + 2));
                }
                i += 1;
                if let Some(next_ch) = body[i..].chars().next() {
                    i += next_ch.len_utf8();
                }
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                if brace_depth == 0 {
                    return None;
                }
                brace_depth -= 1;
                i += 1;
            }
            b'$' if !close_paren && brace_depth == 0 => {
                return Some((&body[start..i], i + 1));
            }
            _ => {
                let ch = body[i..].chars().next()?;
                i += ch.len_utf8();
            }
        }
    }
    None
}

enum TextBodyPiece {
    StyledText(String, CjkTextStyle),
    Math(String),
}

fn push_styled_text_piece(pieces: &mut Vec<TextBodyPiece>, buf: &mut String, style: CjkTextStyle) {
    if buf.is_empty() {
        return;
    }
    let taken = std::mem::take(buf);
    if let Some(TextBodyPiece::StyledText(prev, prev_style)) = pieces.last_mut()
        && *prev_style == style
    {
        prev.push_str(&taken);
        return;
    }
    pieces.push(TextBodyPiece::StyledText(taken, style));
}

fn collect_text_body_pieces(
    body: &str,
    ctx: &mut CjkRewriteContext<'_>,
    style: CjkTextStyle,
    depth: usize,
    pieces: &mut Vec<TextBodyPiece>,
) -> Result<bool, String> {
    if depth > MAX_CJK_REWRITE_DEPTH {
        return Err("CJK math text nesting limit exceeded".into());
    }
    let bytes = body.as_bytes();
    let mut buf = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = body[i..].chars().next().expect("valid utf-8 boundary");
        match ch {
            ' ' | '\t' | '\n' | '\r' => {
                while i < bytes.len() && is_ascii_math_ws(bytes[i]) {
                    i += 1;
                }
                buf.push(' ');
            }
            '%' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            '~' => {
                buf.push(' ');
                i += 1;
            }
            '{' | '}' => {
                i += 1;
            }
            '$' => {
                let Some((math_src, next_i)) = scan_embedded_text_math(body, i + 1, false) else {
                    return Ok(false);
                };
                push_styled_text_piece(pieces, &mut buf, style);
                let rewritten = rewrite_math_mode(math_src, ctx, CjkTextStyle::NORMAL, depth + 1)?;
                pieces.push(TextBodyPiece::Math(rewritten));
                i = next_i;
            }
            '\\' => {
                if i + 1 >= bytes.len() {
                    return Ok(false);
                }
                let next_ch = body[i + 1..].chars().next().expect("valid utf-8 boundary");
                if !next_ch.is_ascii_alphabetic() {
                    let next_i = i + 1 + next_ch.len_utf8();
                    match next_ch {
                        '{' | '}' | '$' | '%' | '&' | '#' | '_' => {
                            buf.push(next_ch);
                            i = next_i;
                        }
                        ' ' | '\t' | '\n' | '\r' => {
                            buf.push(' ');
                            i = next_i;
                        }
                        '(' => {
                            let Some((math_src, end_i)) =
                                scan_embedded_text_math(body, next_i, true)
                            else {
                                return Ok(false);
                            };
                            push_styled_text_piece(pieces, &mut buf, style);
                            let rewritten =
                                rewrite_math_mode(math_src, ctx, CjkTextStyle::NORMAL, depth + 1)?;
                            pieces.push(TextBodyPiece::Math(rewritten));
                            i = end_i;
                        }
                        _ => return Ok(false),
                    }
                } else {
                    let mut cmd_end = i + 1;
                    while cmd_end < bytes.len() && bytes[cmd_end].is_ascii_alphabetic() {
                        cmd_end += 1;
                    }
                    let cmd = &body[i + 1..cmd_end];
                    let after_ws = skip_ascii_ws(body, cmd_end);
                    match cmd {
                        "ldots" | "dots" => {
                            buf.push('\u{2026}');
                            i = after_ws;
                        }
                        "quad" => {
                            buf.push_str("  ");
                            i = after_ws;
                        }
                        "qquad" => {
                            buf.push_str("    ");
                            i = after_ws;
                        }
                        "textbackslash" => {
                            buf.push('\\');
                            i = after_ws;
                        }
                        "textasciicircum" => {
                            buf.push('^');
                            i = after_ws;
                        }
                        "textasciitilde" => {
                            buf.push('~');
                            i = after_ws;
                        }
                        "text" | "mbox" | "textrm" | "textbf" | "textit" | "textsf" | "texttt"
                        | "textnormal" | "textup" | "textsl" | "textsc" | "emph" => {
                            let Some((inner_start, inner_end)) =
                                extract_braced_group(body, after_ws)
                            else {
                                return Ok(false);
                            };
                            let nested_style = match cmd {
                                "textbf" => CjkTextStyle {
                                    bold: true,
                                    italic: style.italic,
                                },
                                "textit" | "textsl" | "emph" => CjkTextStyle {
                                    bold: style.bold,
                                    italic: true,
                                },
                                "textrm" | "textnormal" | "textup" => CjkTextStyle::NORMAL,
                                _ => style,
                            };
                            push_styled_text_piece(pieces, &mut buf, style);
                            if !collect_text_body_pieces(
                                &body[inner_start..inner_end],
                                ctx,
                                nested_style,
                                depth + 1,
                                pieces,
                            )? {
                                return Ok(false);
                            }
                            i = inner_end + 1;
                        }
                        _ => return Ok(false),
                    }
                }
            }
            _ => {
                buf.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    push_styled_text_piece(pieces, &mut buf, style);
    Ok(true)
}

fn rewrite_text_body(
    body: &str,
    ctx: &mut CjkRewriteContext<'_>,
    style: CjkTextStyle,
    depth: usize,
) -> Result<Option<String>, String> {
    let mut pieces = Vec::new();
    if !collect_text_body_pieces(body, ctx, style, depth, &mut pieces)? {
        return Ok(None);
    }
    if pieces.is_empty() {
        return Ok(Some(r"\text{}".to_string()));
    }
    if pieces.len() == 1 {
        return match pieces.pop().expect("len == 1") {
            TextBodyPiece::StyledText(text, st) => {
                Ok(Some(ctx.emit_placeholder(text, st, PlaceholderAtomKind::Ord)?))
            }
            TextBodyPiece::Math(math) => Ok(Some(format!("{{{math}}}"))),
        };
    }
    let mut out = String::from("{");
    for piece in pieces {
        match piece {
            TextBodyPiece::StyledText(text, st) => {
                out.push_str(&ctx.emit_placeholder(text, st, PlaceholderAtomKind::Ord)?);
            }
            TextBodyPiece::Math(math) => {
                out.push_str(&math);
            }
        }
    }
    out.push('}');
    Ok(Some(out))
}

fn unescape_simple_operator_text(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = body[i..].chars().next().expect("valid utf-8 boundary");
        match ch {
            '\\' => {
                if i + 1 >= bytes.len() {
                    return None;
                }
                let next_ch = body[i + 1..].chars().next().expect("valid utf-8 boundary");
                if !next_ch.is_ascii_alphabetic() {
                    let next_i = i + 1 + next_ch.len_utf8();
                    match next_ch {
                        '{' | '}' | '$' | '%' | '&' | '#' | '_' | '-' => {
                            out.push(next_ch);
                            i = next_i;
                        }
                        ' ' | '\t' | '\n' | '\r' | ',' | ':' | ';' => {
                            out.push(' ');
                            i = next_i;
                        }
                        _ => return None,
                    }
                } else {
                    return None;
                }
            }
            ' ' | '\t' | '\n' | '\r' => {
                while i < bytes.len() && is_ascii_math_ws(bytes[i]) {
                    i += 1;
                }
                out.push(' ');
            }
            _ => {
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    let trimmed = out.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Returns `true` when the body of `\mathrm{...}` / `\mathbf{...}` / `\mathit{...}` is a plain
/// label without TeX math structure (so it can become one clean CJK text placeholder rather than
/// fragmenting around spaces).
fn is_plain_math_font_label(body: &str) -> bool {
    !body.bytes().any(|b| {
        matches!(
            b,
            b'\\'
                | b'_'
                | b'^'
                | b'$'
                | b'{'
                | b'}'
                | b'&'
                | b'%'
                | b'+'
                | b'-'
                | b'='
                | b'<'
                | b'>'
                | b'*'
                | b'/'
                | b'('
                | b')'
                | b'['
                | b']'
                | b','
                | b';'
                | b'|'
        )
    })
}

fn rewrite_math_mode(
    src: &str,
    ctx: &mut CjkRewriteContext<'_>,
    ambient_style: CjkTextStyle,
    depth: usize,
) -> Result<String, String> {
    if depth > MAX_CJK_REWRITE_DEPTH {
        return Err("CJK math rewrite nesting limit exceeded".into());
    }
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len() + 64);
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            out.push_str(&src[start..i]);
            continue;
        }

        if b == b'\\' {
            if i + 1 >= bytes.len() {
                out.push('\\');
                break;
            }
            let next_ch = src[i + 1..].chars().next().expect("valid utf-8 boundary");
            if !next_ch.is_ascii_alphabetic() {
                let end = i + 1 + next_ch.len_utf8();
                out.push_str(&src[i..end]);
                i = end;
                continue;
            }

            let mut cmd_end = i + 1;
            while cmd_end < bytes.len() && bytes[cmd_end].is_ascii_alphabetic() {
                cmd_end += 1;
            }
            let cmd = &src[i + 1..cmd_end];

            match cmd {
                "begin" | "end" | "label" | "ref" | "eqref" => {
                    let after_ws = skip_ascii_ws(src, cmd_end);
                    if let Some((_, body_end)) = extract_braced_group(src, after_ws) {
                        out.push_str(&src[i..body_end + 1]);
                        i = body_end + 1;
                    } else {
                        out.push_str(&src[i..cmd_end]);
                        i = cmd_end;
                    }
                    continue;
                }
                "definecolor" => {
                    let mut end = cmd_end;
                    for _ in 0..3 {
                        let after_ws = skip_ascii_ws(src, end);
                        if let Some((_, body_end)) = extract_braced_group(src, after_ws) {
                            end = body_end + 1;
                        } else {
                            break;
                        }
                    }
                    out.push_str(&src[i..end]);
                    i = end;
                    continue;
                }
                "text" | "textrm" | "textbf" | "textit" | "mbox" | "textsf" | "texttt"
                | "textnormal" | "textup" | "textsl" | "emph" => {
                    let after_ws = skip_ascii_ws(src, cmd_end);
                    if let Some((body_start, body_end)) = extract_braced_group(src, after_ws) {
                        let body = &src[body_start..body_end];
                        if ctx.has_missing(body) {
                            let cmd_style = match cmd {
                                "textbf" => CjkTextStyle {
                                    bold: true,
                                    italic: ambient_style.italic,
                                },
                                "textit" | "textsl" | "emph" => CjkTextStyle {
                                    bold: ambient_style.bold,
                                    italic: true,
                                },
                                "textrm" | "textnormal" | "textup" => CjkTextStyle::NORMAL,
                                _ => ambient_style,
                            };
                            if let Some(rewritten) =
                                rewrite_text_body(body, ctx, cmd_style, depth + 1)?
                            {
                                out.push_str(&rewritten);
                                i = body_end + 1;
                                continue;
                            }
                        }
                        out.push_str(&src[i..body_end + 1]);
                        i = body_end + 1;
                    } else {
                        out.push_str(&src[i..cmd_end]);
                        i = cmd_end;
                    }
                    continue;
                }
                "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "bold" => {
                    let after_ws = skip_ascii_ws(src, cmd_end);
                    if let Some((body_start, body_end)) = extract_braced_group(src, after_ws) {
                        let body = &src[body_start..body_end];
                        if ctx.has_missing(body) {
                            let font_style = match cmd {
                                "mathbf" | "bold" => CjkTextStyle {
                                    bold: true,
                                    italic: false,
                                },
                                "mathit" => CjkTextStyle {
                                    bold: false,
                                    italic: true,
                                },
                                _ => CjkTextStyle::NORMAL,
                            };
                            if is_plain_math_font_label(body) {
                                let collapsed =
                                    body.split_whitespace().collect::<Vec<_>>().join(" ");
                                if !collapsed.is_empty() {
                                    let ph = ctx.emit_placeholder(
                                        collapsed,
                                        font_style,
                                        PlaceholderAtomKind::Ord,
                                    )?;
                                    out.push_str(&ph);
                                    i = body_end + 1;
                                    continue;
                                }
                            } else {
                                let inner = rewrite_math_mode(body, ctx, font_style, depth + 1)?;
                                out.push('\\');
                                out.push_str(cmd);
                                out.push('{');
                                out.push_str(&inner);
                                out.push('}');
                                i = body_end + 1;
                                continue;
                            }
                        }
                        out.push_str(&src[i..body_end + 1]);
                        i = body_end + 1;
                    } else {
                        out.push_str(&src[i..cmd_end]);
                        i = cmd_end;
                    }
                    continue;
                }
                "operatorname" | "operatornamewithlimits" => {
                    let mut scan = skip_ascii_ws(src, cmd_end);
                    let has_star = bytes.get(scan) == Some(&b'*');
                    if has_star {
                        scan = skip_ascii_ws(src, scan + 1);
                    }
                    let display_limits = cmd == "operatornamewithlimits" || has_star;
                    if let Some((body_start, body_end)) = extract_braced_group(src, scan) {
                        let body = &src[body_start..body_end];
                        if ctx.has_missing(body)
                            && let Some(op_text) = unescape_simple_operator_text(body)
                        {
                            let ph = ctx.emit_placeholder(
                                op_text,
                                CjkTextStyle::NORMAL,
                                PlaceholderAtomKind::Op { display_limits },
                            )?;
                            out.push_str(&ph);
                            i = body_end + 1;
                            continue;
                        }
                        out.push_str(&src[i..body_end + 1]);
                        i = body_end + 1;
                    } else {
                        out.push_str(&src[i..cmd_end]);
                        i = cmd_end;
                    }
                    continue;
                }
                _ => {
                    out.push_str(&src[i..cmd_end]);
                    i = cmd_end;
                    continue;
                }
            }
        }

        let ch = src[i..].chars().next().expect("valid utf-8 boundary");
        if ctx.is_missing(ch) {
            let run_start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let next_ch = src[i..].chars().next().expect("valid utf-8 boundary");
                if ctx.is_missing(next_ch) {
                    i += next_ch.len_utf8();
                } else {
                    break;
                }
            }
            let run_text = src[run_start..i].to_string();
            let ph = ctx.emit_placeholder(run_text, ambient_style, PlaceholderAtomKind::Ord)?;
            out.push_str(&ph);
            continue;
        }

        out.push(ch);
        i += ch.len_utf8();
    }

    Ok(out)
}

fn rewrite_cjk_placeholders_for_validation(trimmed: &str, font: &MathFont) -> Option<String> {
    let mut ctx = CjkRewriteContext {
        font,
        extra_missing: None,
        measure_with_font: false,
        colors: MarkerColorAllocator::new((0, 0, 0), trimmed),
        placeholders: Vec::new(),
    };
    let rewritten = rewrite_math_mode(trimmed, &mut ctx, CjkTextStyle::NORMAL, 0).ok()?;
    if ctx.placeholders.is_empty() {
        return None;
    }
    Some(rewritten)
}

fn extract_svg_attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let needle = attr.as_bytes();
    let mut pos = 0usize;
    while pos + needle.len() + 2 <= bytes.len() {
        let rel = tag[pos..].find(attr)?;
        let abs = pos + rel;
        pos = abs + needle.len();
        if abs == 0 || !bytes[abs - 1].is_ascii_whitespace() {
            continue;
        }
        let rest = &tag[abs + needle.len()..];
        let Some(after_eq) = rest.strip_prefix("=\"") else {
            continue;
        };
        let end = after_eq.find('"')?;
        return Some(&after_eq[..end]);
    }
    None
}

fn substitute_svg_cjk_placeholders(
    raw_svg: &str,
    placeholders: &[CjkPlaceholder],
    fg_hex: &str,
    cjk_family: &str,
) -> Result<(String, usize), String> {
    let by_hex: HashMap<&str, &CjkPlaceholder> = placeholders
        .iter()
        .map(|ph| (ph.marker_hex.as_str(), ph))
        .collect();
    let escaped_family = escape_xml_text(cjk_family);

    let mut out = String::with_capacity(raw_svg.len() + placeholders.len() * 128);
    let mut fill_stack: Vec<&str> = vec![fg_hex];
    let mut replaced = 0usize;

    for line in raw_svg.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("<g ") {
            let next_fill = extract_svg_attr(trimmed, "fill")
                .unwrap_or_else(|| *fill_stack.last().unwrap_or(&fg_hex));
            fill_stack.push(next_fill);
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if trimmed == "</g>" {
            if fill_stack.len() > 1 {
                fill_stack.pop();
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if trimmed.starts_with("<rect ")
            && let Some(fill) = extract_svg_attr(trimmed, "fill")
            && let Some(ph) = by_hex.get(fill)
        {
            let rx: f32 = extract_svg_attr(trimmed, "x")
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| "missing or invalid placeholder rect x".to_string())?;
            let ry: f32 = extract_svg_attr(trimmed, "y")
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| "missing or invalid placeholder rect y".to_string())?;
            let rh: f32 = extract_svg_attr(trimmed, "height")
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| "missing or invalid placeholder rect height".to_string())?;
            if !rx.is_finite() || !ry.is_finite() || !rh.is_finite() || rh <= 0.0 {
                return Err("non-finite or non-positive placeholder rect geometry".into());
            }

            let box_em_pt = rh;
            let text_font_size = (box_em_pt * CJK_TEXT_OPTICAL_SCALE).max(1.0);
            let text_x = rx + (CJK_PLACEHOLDER_SIDE_PAD_EM * 0.5) * box_em_pt;
            let text_baseline_y = ry + rh * CJK_PLACEHOLDER_ASCENT_RATIO;
            let effective_fill = escape_xml_text(fill_stack.last().copied().unwrap_or(fg_hex));
            let weight_attr = if ph.style.bold {
                r#" font-weight="700""#
            } else {
                ""
            };
            let style_attr = if ph.style.italic {
                r#" font-style="italic""#
            } else {
                ""
            };
            let escaped_text = escape_xml_text(&ph.text);

            out.push_str(&format!(
                r#"<text x="{text_x:.4}" y="{text_baseline_y:.4}" font-family="{escaped_family}" font-size="{text_font_size:.4}" fill="{effective_fill}" stroke="none"{weight_attr}{style_attr} xml:space="preserve">{escaped_text}</text>"#
            ));
            out.push('\n');
            replaced += 1;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }

    Ok((out, replaced))
}

fn build_cjk_hybrid_svg(
    trimmed: &str,
    font: &MathFont,
    display_mode: bool,
    fg_rgb: (u8, u8, u8),
    font_size_pt: Dim,
    em_pt_f32: f32,
    extra_missing: Option<char>,
) -> Result<HybridMathSvg, String> {
    let mut ctx = CjkRewriteContext {
        font,
        extra_missing,
        measure_with_font: true,
        colors: MarkerColorAllocator::new(fg_rgb, trimmed),
        placeholders: Vec::new(),
    };
    let rewritten = rewrite_math_mode(trimmed, &mut ctx, CjkTextStyle::NORMAL, 0)?;

    let ast = parse_latex_ast(&rewritten).map_err(|e| format!("latex parse error: {e}"))?;
    let style = if display_mode {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let tree = layout_with_em_size_pt(&ast, font, style, &font_size_pt)
        .map_err(|e| format!("latex layout error: {e}"))?;

    let em_dev_px = em_pt_f32 * MATH_HIDPI_SCALE;
    let w_em = f32::from_bits(tree.width.to_ieee32_bits());
    let h_em = f32::from_bits(tree.height.to_ieee32_bits());
    let d_em = f32::from_bits(tree.depth.to_ieee32_bits());
    if !w_em.is_finite() || !h_em.is_finite() || !d_em.is_finite() {
        return Err("non-finite latex layout box".into());
    }
    let est_w = (w_em.max(0.0) * em_dev_px).ceil().max(1.0);
    let est_h = ((h_em.max(0.0) + d_em.max(0.0)) * em_dev_px)
        .ceil()
        .max(1.0);
    if est_w > MAX_FORMULA_TEXTURE_WIDTH_PX
        || est_h > MAX_FORMULA_TEXTURE_HEIGHT_PX
        || est_w * est_h > MAX_FORMULA_TEXTURE_PIXELS
    {
        return Err(format!(
            "latex bitmap {est_w}x{est_h} exceeds texture memory guard"
        ));
    }

    let svg_options = SvgOptions {
        font_size_pt,
        color: LatexColor::rgb(fg_rgb.0, fg_rgb.1, fg_rgb.2),
        display: display_mode,
    };
    let svg_image = render_svg_with_metrics(&tree, font, &svg_options)
        .map_err(|e| format!("latex svg error: {e}"))?;

    let fg_hex = rgb8_to_hex(fg_rgb);
    let cjk_family = rich_markdown::resolved_svg_cjk_font_family();
    let (patched_svg, replaced_count) =
        substitute_svg_cjk_placeholders(&svg_image.svg, &ctx.placeholders, &fg_hex, cjk_family)?;

    let width_pt = f32::from_bits(svg_image.width_pt.to_ieee32_bits());
    let height_pt = f32::from_bits(svg_image.height_pt.to_ieee32_bits());
    let baseline_pt = f32::from_bits(svg_image.baseline_pt.to_ieee32_bits());
    Ok(HybridMathSvg {
        svg: patched_svg,
        width_pt,
        height_pt,
        baseline_pt,
        replaced_count,
    })
}

fn rasterize_latex_cjk_hybrid(
    trimmed: &str,
    font: &MathFont,
    display_mode: bool,
    fg_rgb: (u8, u8, u8),
    font_size_pt: Dim,
    em_pt_f32: f32,
    extra_missing: Option<char>,
) -> Result<RenderedMathFormula, String> {
    let svg_doc = build_cjk_hybrid_svg(
        trimmed,
        font,
        display_mode,
        fg_rgb,
        font_size_pt,
        em_pt_f32,
        extra_missing,
    )?;

    let width_pt = svg_doc.width_pt;
    let height_pt = svg_doc.height_pt;
    let baseline_pt = svg_doc.baseline_pt;
    if !width_pt.is_finite()
        || !height_pt.is_finite()
        || !baseline_pt.is_finite()
        || width_pt <= 0.0
        || height_pt <= 0.0
    {
        return Err("non-finite or empty hybrid math svg dimensions".into());
    }

    let src_w_f = (width_pt * MATH_HIDPI_SCALE).ceil().max(1.0);
    let src_h_f = (height_pt * MATH_HIDPI_SCALE).ceil().max(1.0);
    if src_w_f > MAX_FORMULA_TEXTURE_WIDTH_PX
        || src_h_f > MAX_FORMULA_TEXTURE_HEIGHT_PX
        || src_w_f * src_h_f > MAX_FORMULA_TEXTURE_PIXELS
    {
        return Err(format!(
            "latex cjk bitmap {src_w_f}x{src_h_f} exceeds texture memory guard"
        ));
    }

    // Use 72 DPI so `width="...pt" height="...pt"` maps 1:1 to logical DIP (identical to
    // `latex-rust::render_png` at 144 DPI = 72 * 2x HiDPI).
    let opts = rich_markdown::shared_hardened_usvg_options(72.0);
    let tree = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        usvg::Tree::from_str(&svg_doc.svg, &opts)
    }))
    .map_err(|_| "usvg panicked while parsing hybrid math svg".to_string())?
    .map_err(|e| format!("usvg parse error on hybrid math svg: {e}"))?;

    let tree_size = tree.size();
    let tree_w = tree_size.width();
    let tree_h = tree_size.height();
    if !tree_w.is_finite() || !tree_h.is_finite() || tree_w <= 0.0 || tree_h <= 0.0 {
        return Err(format!("invalid hybrid math svg size: {tree_w}x{tree_h}"));
    }

    let src_w = src_w_f as u32;
    let src_h = src_h_f as u32;
    let dst_w = src_w.saturating_add(FORMULA_PAD_DEV_PX * 2);
    let dst_h = src_h.saturating_add(FORMULA_PAD_DEV_PX * 2);
    if (dst_w as f32) > MAX_FORMULA_TEXTURE_WIDTH_PX
        || (dst_h as f32) > MAX_FORMULA_TEXTURE_HEIGHT_PX
        || (dst_w as f32) * (dst_h as f32) > MAX_FORMULA_TEXTURE_PIXELS
    {
        return Err(format!(
            "padded latex cjk bitmap {dst_w}x{dst_h} exceeds texture memory guard"
        ));
    }

    let mut pixmap = tiny_skia::Pixmap::new(dst_w, dst_h)
        .ok_or_else(|| format!("failed to allocate {dst_w}x{dst_h} math pixmap"))?;
    let pad = FORMULA_PAD_DEV_PX as f32;
    let transform = tiny_skia::Transform::from_row(
        MATH_HIDPI_SCALE,
        0.0,
        0.0,
        MATH_HIDPI_SCALE,
        pad,
        pad,
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // `tiny-skia` outputs premultiplied RGBA; GPUI `RenderImage` expects straight BGRA.
    let mut bytes = pixmap.take();
    for chunk in bytes.chunks_exact_mut(4) {
        swap_rgba_pa_to_bgra(chunk);
    }
    let bgra = image::RgbaImage::from_raw(dst_w, dst_h, bytes)
        .ok_or_else(|| "failed to assemble BGRA RenderImage frame for hybrid math".to_string())?;
    let render_image = Arc::new(RenderImage::new(vec![image::Frame::new(bgra)]));

    let logical_width_px = dst_w as f32 / MATH_HIDPI_SCALE;
    let logical_height_px = dst_h as f32 / MATH_HIDPI_SCALE;
    let baseline_dev_px = (baseline_pt.max(0.0) * MATH_HIDPI_SCALE) + pad;
    let logical_baseline_px = (baseline_dev_px / MATH_HIDPI_SCALE).clamp(0.0, logical_height_px);

    Ok(RenderedMathFormula {
        image: render_image,
        device_width: dst_w,
        device_height: dst_h,
        logical_width_px,
        logical_height_px,
        logical_baseline_px,
    })
}

/// Fast validation checking whether `latex` parses cleanly in `latex-rust` within memory limits
/// (including CJK / non-STIX text segments handled by the hybrid SVG pipeline).
pub fn is_parseable_latex(latex: &str) -> bool {
    let trimmed = latex.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FORMULA_SOURCE_BYTES {
        return false;
    }
    if parse_latex_ast(trimmed).is_ok() {
        return true;
    }
    if !trimmed.is_ascii()
        && let Some(font) = stix_math_font()
        && formula_has_non_stix_chars(trimmed, font)
        && let Some(rewritten) = rewrite_cjk_placeholders_for_validation(trimmed, font)
    {
        return parse_latex_ast(&rewritten).is_ok();
    }
    false
}

/// Parses, lays out with embedded STIX Two Math, rasterizes at 2x HiDPI with transparent
/// background and theme ink color, converts RGBA -> BGRA, and builds an `Arc<gpui::RenderImage>`.
/// Pure ASCII / STIX-supported formulas stay on the zero-overhead `latex-rust` PNG fast path;
/// formulas containing CJK / non-STIX glyphs (or returning `MissingGlyph`) seamlessly use the
/// pure-Rust hybrid SVG + `resvg` system-font pipeline (`WO-172`).
pub fn rasterize_latex_to_render_image(
    latex: &str,
    display_mode: bool,
    fg_rgb: (u8, u8, u8),
    font_size_px: f32,
) -> Result<RenderedMathFormula, String> {
    let trimmed = latex.trim();
    if trimmed.is_empty() {
        return Err("empty latex expression".into());
    }
    if trimmed.len() > MAX_FORMULA_SOURCE_BYTES {
        return Err("latex expression exceeds source byte limit".into());
    }

    let font =
        stix_math_font().ok_or_else(|| "embedded STIX Two Math font unavailable".to_string())?;

    let base_px = if font_size_px.is_finite() {
        font_size_px.clamp(12.0, 48.0)
    } else {
        16.0
    };
    let optical_scale = if display_mode {
        DISPLAY_OPTICAL_SCALE
    } else {
        INLINE_OPTICAL_SCALE
    };
    let em_half_pt = ((base_px * optical_scale) * 2.0).round().max(2.0) as i64;
    let font_size_pt = Dim::ratio(em_half_pt, 2);
    let em_pt_f32 = em_half_pt as f32 / 2.0;

    if formula_has_non_stix_chars(trimmed, font) {
        return rasterize_latex_cjk_hybrid(
            trimmed,
            font,
            display_mode,
            fg_rgb,
            font_size_pt,
            em_pt_f32,
            None,
        );
    }

    let ast = parse_latex_ast(trimmed).map_err(|e| format!("latex parse error: {e}"))?;
    let style = if display_mode {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let tree = match layout_with_em_size_pt(&ast, font, style, &font_size_pt) {
        Ok(tree) => tree,
        Err(LatexError::Font(LatexFontError::MissingGlyph { ch })) => {
            return rasterize_latex_cjk_hybrid(
                trimmed,
                font,
                display_mode,
                fg_rgb,
                font_size_pt,
                em_pt_f32,
                Some(ch),
            );
        }
        Err(e) => return Err(format!("latex layout error: {e}")),
    };

    let em_dev_px = em_pt_f32 * MATH_HIDPI_SCALE;
    let w_em = f32::from_bits(tree.width.to_ieee32_bits());
    let h_em = f32::from_bits(tree.height.to_ieee32_bits());
    let d_em = f32::from_bits(tree.depth.to_ieee32_bits());
    if !w_em.is_finite() || !h_em.is_finite() || !d_em.is_finite() {
        return Err("non-finite latex layout box".into());
    }

    let est_w = (w_em.max(0.0) * em_dev_px).ceil().max(1.0);
    let est_h = ((h_em.max(0.0) + d_em.max(0.0)) * em_dev_px).ceil().max(1.0);
    if est_w > MAX_FORMULA_TEXTURE_WIDTH_PX
        || est_h > MAX_FORMULA_TEXTURE_HEIGHT_PX
        || est_w * est_h > MAX_FORMULA_TEXTURE_PIXELS
    {
        return Err(format!(
            "latex bitmap {est_w}x{est_h} exceeds texture memory guard"
        ));
    }

    let options = PngOptions {
        font_size_pt,
        dpi: Dim::from_i64(MATH_RENDER_DPI),
        color: LatexColor::rgb(fg_rgb.0, fg_rgb.1, fg_rgb.2),
        background: PngBackground::Transparent,
        display: display_mode,
    };
    let png_bytes = render_png(&tree, font, &options).map_err(|e| format!("latex png error: {e}"))?;

    let decoded = image::load_from_memory_with_format(&png_bytes, image::ImageFormat::Png)
        .map_err(|e| format!("png decode error: {e}"))?
        .into_rgba8();
    let (src_w, src_h) = decoded.dimensions();
    if src_w == 0 || src_h == 0 {
        return Err("decoded empty formula bitmap".into());
    }

    let dst_w = src_w.saturating_add(FORMULA_PAD_DEV_PX * 2);
    let dst_h = src_h.saturating_add(FORMULA_PAD_DEV_PX * 2);
    let mut bgra = image::RgbaImage::from_pixel(dst_w, dst_h, image::Rgba([0, 0, 0, 0]));
    for y in 0..src_h {
        for x in 0..src_w {
            let [r, g, b, a] = decoded.get_pixel(x, y).0;
            // GPUI `RenderImage` requires BGRA channel order (`gpui::platform`: swap R and B).
            bgra.put_pixel(
                x + FORMULA_PAD_DEV_PX,
                y + FORMULA_PAD_DEV_PX,
                image::Rgba([b, g, r, a]),
            );
        }
    }

    let render_image = Arc::new(RenderImage::new(vec![image::Frame::new(bgra)]));
    let logical_width_px = dst_w as f32 / MATH_HIDPI_SCALE;
    let logical_height_px = dst_h as f32 / MATH_HIDPI_SCALE;
    let baseline_dev_px = (h_em.max(0.0) * em_dev_px) + FORMULA_PAD_DEV_PX as f32;
    let logical_baseline_px =
        (baseline_dev_px / MATH_HIDPI_SCALE).clamp(0.0, logical_height_px);

    Ok(RenderedMathFormula {
        image: render_image,
        device_width: dst_w,
        device_height: dst_h,
        logical_width_px,
        logical_height_px,
        logical_baseline_px,
    })
}

struct MathCacheEntry {
    last_used: u64,
    value: Option<RenderedMathFormula>,
}

/// Bounded LRU cache for rasterized LaTeX formulas (`WO-147` GPU texture & memory bound).
pub struct MathRenderCache {
    capacity: usize,
    clock: u64,
    entries: HashMap<MathCacheKey, MathCacheEntry>,
    pending_gpu_drops: Vec<Arc<RenderImage>>,
}

impl MathRenderCache {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            clock: 0,
            entries: HashMap::with_capacity(cap.min(256)),
            pending_gpu_drops: Vec::new(),
        }
    }

    #[allow(dead_code)]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[allow(dead_code)]
    pub fn contains_key(&self, key: &MathCacheKey) -> bool {
        self.entries.contains_key(key)
    }

    /// Looks up `(latex, display_mode, fg_rgb, font_size_px)` in the LRU cache, rasterizing on
    /// miss and evicting the least-recently-used entry when at capacity.
    pub fn get_or_render(
        &mut self,
        latex: &str,
        display_mode: bool,
        fg_rgb: (u8, u8, u8),
        font_size_px: f32,
    ) -> Option<RenderedMathFormula> {
        let key = MathCacheKey::new(latex, display_mode, fg_rgb, font_size_px);
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;

        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = now;
            return entry.value.clone();
        }

        let rendered = rasterize_latex_to_render_image(&key.latex, display_mode, fg_rgb, font_size_px).ok();

        if self.entries.len() >= self.capacity {
            self.evict_lru();
        }
        self.entries.insert(
            key,
            MathCacheEntry {
                last_used: now,
                value: rendered.clone(),
            },
        );
        rendered
    }

    fn evict_lru(&mut self) {
        let victim_key = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        if let Some(key) = victim_key
            && let Some(evicted) = self.entries.remove(&key)
            && let Some(rendered) = evicted.value
        {
            if self.pending_gpu_drops.len() >= MAX_PENDING_GPU_DROPS {
                self.pending_gpu_drops.remove(0);
            }
            self.pending_gpu_drops.push(rendered.image);
        }
    }

    /// Drains evicted `Arc<RenderImage>` handles so the GPUI window can release their GPU atlas slots.
    pub fn drain_evicted_images(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.pending_gpu_drops)
    }
}

fn global_math_cache() -> &'static Mutex<MathRenderCache> {
    static CACHE: OnceLock<Mutex<MathRenderCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(MathRenderCache::new(DEFAULT_MATH_CACHE_CAPACITY)))
}

/// Fetches or rasterizes a formula from the global bounded 128-entry LRU cache.
pub fn render_math_cached(
    latex: &str,
    display_mode: bool,
    fg_rgb: (u8, u8, u8),
    font_size_px: f32,
) -> Option<RenderedMathFormula> {
    let mut cache = global_math_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.get_or_render(latex, display_mode, fg_rgb, font_size_px)
}

/// Releases any GPU sprite-atlas textures for `RenderImage`s recently evicted from the LRU cache.
pub fn drain_evicted_math_images(window: &mut Window) {
    let evicted = {
        let mut cache = global_math_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.drain_evicted_images()
    };
    for image in evicted {
        let _ = window.drop_image(image);
    }
}

// ============================================================================
// GPUI `MarkdownExtensions` Plugins (Block Display Card + Inline Baseline Flow)
// ============================================================================

#[derive(Debug, Clone)]
struct ParsedMathNode {
    latex: SharedString,
    raw_source: SharedString,
}

struct DisplayMathBlockState {
    scroll_handle: ScrollHandle,
}

/// Checks that an `mdast::Node::Math` source slice actually carries a closing `$$` fence line
/// (stripping leading blockquote `>` prefixes so `> $$\n> x^2\n> $$` is recognized cleanly)
/// so an unclosed streaming `$$\n...` block stays literal text until its closing `$$` arrives.
fn is_closed_display_math_source(node_source: Option<&str>) -> bool {
    let Some(src) = node_source else {
        return true;
    };
    let trimmed = src.trim();
    let mut lines = trimmed.lines();
    let Some(first_line) = lines.next() else {
        return false;
    };
    let Some(last_line) = lines.next_back() else {
        return false;
    };
    let first = strip_blockquote_and_ws(first_line);
    let open_len = first.bytes().take_while(|&b| b == b'$').count();
    if open_len < 2 {
        return false;
    }
    let last = strip_blockquote_and_ws(last_line);
    last.len() >= open_len && last.bytes().all(|b| b == b'$')
}

/// Core `DisplayMathPlugin` parser logic shared with unit tests.
fn parse_display_math_source(value: &str, raw_src: Option<&str>) -> Option<ParsedMathNode> {
    if !is_closed_display_math_source(raw_src) {
        return None;
    }
    let trimmed = value.trim();
    if !is_parseable_latex(trimmed) {
        return None;
    }
    let raw_text = raw_src
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("$$\n{trimmed}\n$$"));
    Some(ParsedMathNode {
        latex: SharedString::from(trimmed.to_string()),
        raw_source: SharedString::from(raw_text),
    })
}

/// Validates a candidate `mdast::Node::InlineMath` slice against Pandoc / KaTeX single-dollar
/// boundaries while allowing explicit double-dollar inline math (`$$...$$`, used for normalized
/// `\(...\)` adjacent to digits/letters and downgraded table/list formulas).
fn validate_inline_math_slice(source: &str, range: Range<usize>, value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_FORMULA_SOURCE_BYTES {
        return None;
    }

    if let Some(raw_slice) = source.get(range.start..range.end) {
        // Single-dollar inline math enforces strict Pandoc / KaTeX boundaries.
        if raw_slice.starts_with('$') && !raw_slice.starts_with("$$") {
            if !is_valid_inline_dollar_bounds(source, range.start, range.end) {
                return None;
            }
        }
    }

    if !is_parseable_latex(trimmed) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Validates an `mdast::Node::InlineMath` node against our strict Pandoc / KaTeX boundary rules.
fn validate_inline_math_mdast(node: &mdast::Node, parse_cx: &MarkdownParseContext<'_>) -> Option<String> {
    let mdast::Node::InlineMath(math) = node else {
        return None;
    };
    if let Some(pos) = node.position() {
        validate_inline_math_slice(
            parse_cx.source(),
            pos.start.offset..pos.end.offset,
            &math.value,
        )
    } else {
        let trimmed = math.value.trim();
        if trimmed.is_empty()
            || trimmed.len() > MAX_FORMULA_SOURCE_BYTES
            || !is_parseable_latex(trimmed)
        {
            return None;
        }
        Some(trimmed.to_string())
    }
}

struct DisplayMathPlugin {
    item_id: String,
    shell: Option<WeakEntity<WorkbenchShell>>,
}

impl MarkdownPlugin for DisplayMathPlugin {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        WORKBENCH_DISPLAY_MATH_BLOCK_NAME
    }

    fn parse(&self, node: &mdast::Node, parse_cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Math(math) = node else {
            return None;
        };
        let data = parse_display_math_source(&math.value, parse_cx.node_source(node))?;
        let plain_text = data.raw_source.clone();
        Some(
            MarkdownNode::new(WORKBENCH_DISPLAY_MATH_BLOCK_NAME, data)
                .text(plain_text.clone())
                .markdown(plain_text),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        drain_evicted_math_images(window);

        let Some(parsed) = node.data::<ParsedMathNode>() else {
            return div().into_any_element();
        };

        let theme = cx.global::<GpuiTheme>().clone();
        let fg_rgb = hsla_to_rgb8(theme.text);
        let font_size_px = theme.typo.prose_size;
        let span_key = node.source_range().map(|r| r.start as u64).unwrap_or(0);
        let block_key = SharedString::from(format!("msg-math-{}-{span_key}", self.item_id));
        let copy_fb_key = format!("math:{}:{span_key}", self.item_id);
        let is_copied = self
            .shell
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .is_some_and(|sh| sh.read(cx).copied_feedback_key() == Some(copy_fb_key.as_str()));

        let Some(rendered) = render_math_cached(&parsed.latex, true, fg_rgb, font_size_px) else {
            // Graceful fallback when layout/glyph rendering fails: show raw LaTeX text safely.
            return div()
                .id(ElementId::Name(SharedString::from(format!(
                    "{block_key}-fallback"
                ))))
                .w_full()
                .px(px(12.))
                .py(px(10.))
                .rounded(theme.r_lg)
                .bg(theme.inset)
                .border_1()
                .border_color(theme.line)
                .font(theme.fonts.mono_font.clone())
                .text_size(px(theme.typo.prose_size))
                .text_color(theme.text)
                .child(parsed.raw_source.clone())
                .into_any_element();
        };

        let block_state = window.use_keyed_state(
            ElementId::Name(SharedString::from(format!("{block_key}-state"))),
            cx,
            |_, _| DisplayMathBlockState {
                scroll_handle: ScrollHandle::default(),
            },
        );
        let scroll_handle = block_state.read(cx).scroll_handle.clone();
        let is_overflowing = f32::from(
            (scroll_handle.content_size().width - scroll_handle.viewport_bounds().size.width)
                .max(px(0.)),
        ) > 0.5;

        let copy_shell = self.shell.clone();
        let latex_for_copy = parsed.latex.to_string();

        div()
            .id(ElementId::Name(SharedString::from(format!(
                "{block_key}-card"
            ))))
            .w_full()
            .min_w(px(0.))
            .rounded(theme.r_lg)
            .bg(theme.inset)
            .border_1()
            .border_color(theme.line)
            .px(px(14.))
            .pt(px(10.))
            .pb(px(12.))
            .flex()
            .flex_col()
            .gap(px(6.))
            // Compact top-right copy action bar (`wo_003` compliant: >= 15px UI font size).
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "{block_key}-copy"
                            ))))
                            .h(px(28.))
                            .px(px(8.))
                            .rounded(theme.r_control)
                            .bg(if is_copied {
                                theme.signal_success.opacity(0.12)
                            } else {
                                theme.panel.opacity(0.92)
                            })
                            .border_1()
                            .border_color(if is_copied {
                                theme.signal_success.opacity(0.42)
                            } else {
                                theme.line
                            })
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                            .active(|s| s.bg(theme.active))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.))
                            .tooltip(|window, cx| Tooltip::new("复制 LaTeX 原文").build(window, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                GlobalState::suppress_text_selection(cx);
                                cx.stop_propagation();
                            })
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                if let Some(sh) = copy_shell.as_ref().and_then(WeakEntity::upgrade) {
                                    sh.update(cx, |this, cx| {
                                        this.copy_text_to_clipboard(
                                            copy_fb_key.clone(),
                                            latex_for_copy.clone(),
                                            cx,
                                        );
                                    });
                                } else {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        latex_for_copy.clone(),
                                    ));
                                }
                            })
                            .child(
                                svg()
                                    .path(if is_copied {
                                        IconName::Check.path()
                                    } else {
                                        IconName::Copy.path()
                                    })
                                    .size(px(14.))
                                    .text_color(if is_copied {
                                        theme.good_ink
                                    } else {
                                        theme.text_muted
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(theme.typo.ui_size))
                                    .text_color(if is_copied {
                                        theme.good_ink
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(if is_copied {
                                        "已复制"
                                    } else {
                                        "复制 LaTeX"
                                    }),
                            ),
                    ),
            )
            // Horizontally scrollable centered formula viewport.
            .child(
                div()
                    .w_full()
                    .min_w(px(0.))
                    .relative()
                    .child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "{block_key}-viewport"
                            ))))
                            .w_full()
                            .overflow_hidden()
                            .track_scroll(&scroll_handle)
                            .when(is_overflowing, |el| el.pb(px(12.)))
                            .child(
                                div()
                                    .min_w_full()
                                    .w(px(rendered.logical_width_px + 16.0))
                                    .px(px(8.))
                                    .py(px(4.))
                                    .flex()
                                    .justify_center()
                                    .items_center()
                                    .child(
                                        img(rendered.image.clone())
                                            .w(px(rendered.logical_width_px))
                                            .h(px(rendered.logical_height_px))
                                            .flex_shrink_0()
                                            .object_fit(ObjectFit::Contain),
                                    ),
                            ),
                    )
                    .child(table::horizontal_wheel_area(
                        ElementId::Name(SharedString::from(format!("{block_key}-wheel"))),
                        &scroll_handle,
                    ))
                    .child(
                        div().absolute().inset_0().child(
                            Scrollbar::horizontal(&scroll_handle)
                                .id(ElementId::Name(SharedString::from(format!(
                                    "{block_key}-scrollbar"
                                ))))
                                .mode(ScrollbarMode::Always)
                                .viewport_from_layout(),
                        ),
                    ),
            )
            .into_any_element()
    }
}

struct InlineMathPlugin;

impl MarkdownPlugin for InlineMathPlugin {
    fn name(&self) -> &str {
        WORKBENCH_INLINE_MATH_NAME
    }

    fn parse(&self, node: &mdast::Node, parse_cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let latex = validate_inline_math_mdast(node, parse_cx)?;
        let raw_source = parse_cx
            .node_source(node)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("${latex}$"));
        let shared_raw = SharedString::from(raw_source);
        let data = ParsedMathNode {
            latex: SharedString::from(latex),
            raw_source: shared_raw.clone(),
        };
        Some(
            MarkdownNode::new(WORKBENCH_INLINE_MATH_NAME, data)
                .text(shared_raw.clone())
                .markdown(shared_raw),
        )
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        window: &mut Window,
        _cx: &mut App,
    ) -> Option<InlineElement> {
        drain_evicted_math_images(window);

        let parsed = node.data::<ParsedMathNode>()?;
        let fg_rgb = hsla_to_rgb8(context.text_style().color);
        let font_size_px = f32::from(context.font_size()).max(12.0);
        let rendered = render_math_cached(&parsed.latex, false, fg_rgb, font_size_px)?;

        Some(
            InlineElement::new(
                div().px(px(1.5)).child(
                    img(rendered.image)
                        .w(px(rendered.logical_width_px))
                        .h(px(rendered.logical_height_px))
                        .object_fit(ObjectFit::Contain),
                ),
            )
            .with_baseline(px(rendered.logical_baseline_px)),
        )
    }
}

/// Attaches both display (`$$...$$`) and inline (`$...$`) LaTeX math plugins onto an existing
/// [`MarkdownExtensions`] registry.
pub fn attach_math_markdown_extensions(
    extensions: MarkdownExtensions,
    item_id: String,
    shell: Option<WeakEntity<WorkbenchShell>>,
) -> MarkdownExtensions {
    extensions
        .plugin(DisplayMathPlugin { item_id, shell })
        .plugin(InlineMathPlugin)
}

/// Builds a standalone [`MarkdownExtensions`] registry for messages that contain LaTeX math
/// without GFM tables.
pub fn transcript_math_markdown_extensions(
    item_id: String,
    shell: Option<WeakEntity<WorkbenchShell>>,
) -> MarkdownExtensions {
    attach_math_markdown_extensions(
        MarkdownExtensions::default().parser_revision(WORKBENCH_MATH_PARSER_REVISION),
        item_id,
        shell,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use workbench_core::theme::{ColorPalette, ThemeMode};

    fn palette_rgb(hex: u32) -> (u8, u8, u8) {
        (((hex >> 16) & 0xff) as u8, ((hex >> 8) & 0xff) as u8, (hex & 0xff) as u8)
    }

    fn assert_valid_bgra_render_image(
        rendered: &RenderedMathFormula,
        expected_rgb: (u8, u8, u8),
        label: &str,
    ) {
        assert!(rendered.device_width > 0, "{label}: width must be > 0");
        assert!(rendered.device_height > 0, "{label}: height must be > 0");
        assert!(
            rendered.logical_width_px > 0.0 && rendered.logical_height_px > 0.0,
            "{label}: logical dimensions must be positive"
        );
        assert!(
            (rendered.logical_width_px * MATH_HIDPI_SCALE - rendered.device_width as f32).abs()
                < 0.01,
            "{label}: logical width must match 2x HiDPI scale"
        );
        assert!(
            (rendered.logical_height_px * MATH_HIDPI_SCALE - rendered.device_height as f32).abs()
                < 0.01,
            "{label}: logical height must match 2x HiDPI scale"
        );
        assert!(
            rendered.logical_baseline_px >= 0.0
                && rendered.logical_baseline_px <= rendered.logical_height_px,
            "{label}: baseline must lie within logical height"
        );

        let size = rendered.image.size(0);
        assert_eq!(size.width.0 as u32, rendered.device_width, "{label}: frame width");
        assert_eq!(size.height.0 as u32, rendered.device_height, "{label}: frame height");

        let bytes = rendered
            .image
            .as_bytes(0)
            .expect("RenderImage frame 0 must expose BGRA pixel bytes");
        assert_eq!(
            bytes.len(),
            (rendered.device_width as usize) * (rendered.device_height as usize) * 4,
            "{label}: BGRA buffer byte length mismatch"
        );

        let mut opaque_ink_pixels = 0usize;
        let mut transparent_pixels = 0usize;
        for px in bytes.chunks_exact(4) {
            let [b, g, r, a] = [px[0], px[1], px[2], px[3]];
            if a == 0 {
                transparent_pixels += 1;
            } else if a == 255 {
                opaque_ink_pixels += 1;
                // Verify BGRA byte order: channel 0 is B, channel 1 is G, channel 2 is R.
                assert!(
                    b.abs_diff(expected_rgb.2) <= 2
                        && g.abs_diff(expected_rgb.1) <= 2
                        && r.abs_diff(expected_rgb.0) <= 2,
                    "{label}: expected BGRA ({}, {}, {}), got ({b}, {g}, {r}, {a})",
                    expected_rgb.2,
                    expected_rgb.1,
                    expected_rgb.0
                );
            }
        }
        assert!(
            opaque_ink_pixels > 0,
            "{label}: rendered formula must contain visible ink pixels"
        );
        assert!(
            transparent_pixels > 0,
            "{label}: rendered formula must preserve transparent background"
        );
    }

    #[test]
    fn wo161_fast_path_and_block_inline_delimiter_parsing() {
        assert!(!may_contain_latex_math("普通中文与 English 文本，不含任何公式。"));
        assert!(may_contain_latex_math(r"角度 $\Delta\theta_{\text{CW}}$ 顺时针"));
        assert!(may_contain_latex_math(r"行内 \(x^2 + y^2 = r^2\) 公式"));
        assert!(may_contain_latex_math(r"块级 \[\frac{a}{b}\] 公式"));

        // Inline `$...$` including the exact real-world screenshot expression.
        let segs = parse_latex_segments(
            r"顺时针转角 $\Delta\theta_{\text{CW}}$ 满足 $x^2 + y^2 = r^2$ 与 $\frac{a}{b}$。",
        );
        assert_eq!(
            segs,
            vec![
                MathSegment::Text("顺时针转角 ".into()),
                MathSegment::Inline {
                    latex: r"\Delta\theta_{\text{CW}}".into(),
                    raw: r"$\Delta\theta_{\text{CW}}$".into(),
                },
                MathSegment::Text(" 满足 ".into()),
                MathSegment::Inline {
                    latex: "x^2 + y^2 = r^2".into(),
                    raw: "$x^2 + y^2 = r^2$".into(),
                },
                MathSegment::Text(" 与 ".into()),
                MathSegment::Inline {
                    latex: r"\frac{a}{b}".into(),
                    raw: r"$\frac{a}{b}$".into(),
                },
                MathSegment::Text("。".into()),
            ]
        );

        // Inline `\(...\)` and display `\[...\]` + single-line & multi-line `$$...$$`.
        let mixed = concat!(
            "前文 \\(a + b\\) 后文\n",
            "$$E = mc^2$$\n",
            "$$\n\\frac{-b \\pm \\sqrt{b^2-4ac}}{2a}\n$$\n",
            "\\[\n\\begin{pmatrix} 1 & 2 \\\\ 3 & 4 \\end{pmatrix}\n\\]"
        );
        let segs = parse_latex_segments(mixed);
        let formulas: Vec<(bool, &str)> = segs
            .iter()
            .filter_map(|s| match s {
                MathSegment::Inline { latex, .. } => Some((false, latex.as_str())),
                MathSegment::Display { latex, .. } => Some((true, latex.as_str())),
                MathSegment::Text(_) => None,
            })
            .collect();
        assert_eq!(
            formulas,
            vec![
                (false, "a + b"),
                (true, "E = mc^2"),
                (true, r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}"),
                (true, r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}"),
            ]
        );
    }

    #[test]
    fn wo161_whitelist_excludes_code_currency_and_env_vars() {
        let fenced_and_inline_code = concat!(
            "```bash\n",
            "echo $P4D_CLI_PATH $HOME\n",
            "echo $$NOT_MATH$$\n",
            "```\n",
            "~~~powershell\n",
            "$env:PATH\n",
            "~~~\n",
            "行内代码 `$\\Delta\\theta$` 与 ``$$x^2$$`` 不应解析。"
        );
        assert_eq!(
            parse_latex_segments(fenced_and_inline_code),
            vec![MathSegment::Text(fenced_and_inline_code.into())]
        );

        let currency_cases = [
            "单价 $100 起",
            "预算在 $50 - $80 之间",
            "区间 $100-$200 和 $300–$400 都不应触发公式",
            "全角破折号 $12—$34、中文标点 $12，$34 与表情 $12🚀$34 均不触发且不 panic",
            "价格 100$ - 200$ 也不应触发",
            "空格定界 $ x + y $ 不符合 Pandoc 规则",
        ];
        for case in currency_cases {
            assert_eq!(
                parse_latex_segments(case),
                vec![MathSegment::Text(case.into())],
                "currency/spacing case must not be parsed as math: {case}"
            );
        }

        let env_cases = [
            "运行 $env:P4D_CLI_PATH delegate status",
            "路径 $env:PATH 与 $HOME 和 $P4D_CLI_PATH",
            "拼接 $HOME/$USER 以及 $env:PATH;$env:TEMP",
        ];
        for case in env_cases {
            assert_eq!(
                parse_latex_segments(case),
                vec![MathSegment::Text(case.into())],
                "env var case must not be parsed as math: {case}"
            );
        }

        // Mixed sentence: stray `$100` and `$env:P4D_CLI_PATH` alongside real inline math!
        let mixed = r"价格 $100-$200，变量 $env:P4D_CLI_PATH，转角 $\Delta\theta_{\text{CW}}$。";
        let segs = parse_latex_segments(mixed);
        assert_eq!(
            segs,
            vec![
                MathSegment::Text("价格 $100-$200，变量 $env:P4D_CLI_PATH，转角 ".into()),
                MathSegment::Inline {
                    latex: r"\Delta\theta_{\text{CW}}".into(),
                    raw: r"$\Delta\theta_{\text{CW}}$".into(),
                },
                MathSegment::Text("。".into()),
            ]
        );

        // Normalization escapes stray `$` so `markdown-rs` never pairs `$100` with `$\Delta...$`,
        // while preserving exact bidirectional byte offsets for `WO-050`.
        let norm = normalize_latex_markdown(mixed).expect("mixed line should normalize stray $");
        assert!(norm.display.contains(r"\$100-\$200"));
        assert!(norm.display.contains(r"\$env:P4D_CLI_PATH"));
        assert!(norm.display.contains(r"$\Delta\theta_{\text{CW}}$"));
        let formula_raw_start = mixed.find(r"$\Delta").unwrap();
        let formula_raw_end = formula_raw_start + r"$\Delta\theta_{\text{CW}}$".len();
        let mapped_display = norm.raw_to_display_range(formula_raw_start..formula_raw_end);
        assert_eq!(
            &norm.display[mapped_display.clone()],
            r"$\Delta\theta_{\text{CW}}$"
        );
        assert_eq!(
            norm.display_to_raw_range(mapped_display, mixed.len()),
            formula_raw_start..formula_raw_end
        );
    }

    #[test]
    fn wo161_streaming_unclosed_and_invalid_latex_fallback_gracefully() {
        let streaming_inline = r"正在推导 $\Delta\theta_{\text{CW}";
        assert_eq!(
            parse_latex_segments(streaming_inline),
            vec![MathSegment::Text(streaming_inline.into())]
        );

        let streaming_display = "推导如下：\n$$\n\\frac{-b \\pm \\sqrt{b^2-4ac";
        assert_eq!(
            parse_latex_segments(streaming_display),
            vec![MathSegment::Text(streaming_display.into())]
        );

        let streaming_bracket = r"\[ \begin{pmatrix} 1 & 2 \\ 3";
        assert_eq!(
            parse_latex_segments(streaming_bracket),
            vec![MathSegment::Text(streaming_bracket.into())]
        );

        // Cross-blank-line unclosed `$` must not pair with a later paragraph's `$`.
        let cross_blank = "第一段 $unclosed\n\n第二段 $x^2$ 正常";
        assert_eq!(
            parse_latex_segments(cross_blank),
            vec![
                MathSegment::Text("第一段 $unclosed\n\n第二段 ".into()),
                MathSegment::Inline {
                    latex: "x^2".into(),
                    raw: "$x^2$".into(),
                },
                MathSegment::Text(" 正常".into()),
            ]
        );

        // Invalid LaTeX returns Err cleanly (zero panic) and `is_parseable_latex` rejects it.
        assert!(!is_parseable_latex(r"\definitelyNotARealLatexCommand{1}"));
        assert!(
            rasterize_latex_to_render_image(
                r"\definitelyNotARealLatexCommand{1}",
                false,
                (230, 232, 236),
                16.0
            )
            .is_err()
        );
    }

    #[test]
    fn wo161_real_latex_rust_rasterizes_dark_light_bgra_render_images() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let light_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Light).text);
        // Distinct non-grayscale accent ink specifically catches any R<->B channel inversion.
        let channel_check_ink = (220u8, 120u8, 40u8);

        let formulas = [
            ("delta_theta_cw", r"\Delta\theta_{\text{CW}}", false),
            (
                "quadratic",
                r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}",
                true,
            ),
            (
                "matrix",
                r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
                true,
            ),
        ];

        for (name, latex, display_mode) in formulas {
            for (theme_label, rgb) in [
                ("dark", dark_ink),
                ("light", light_ink),
                ("channel_check", channel_check_ink),
            ] {
                let rendered = rasterize_latex_to_render_image(latex, display_mode, rgb, 16.0)
                    .unwrap_or_else(|e| panic!("{name}/{theme_label} should rasterize: {e}"));
                assert_valid_bgra_render_image(&rendered, rgb, &format!("{name}/{theme_label}"));
            }
        }
    }

    #[test]
    fn wo161_lru_cache_hits_and_evicts_oldest_entries_when_over_capacity() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let mut cache = MathRenderCache::new(3);
        assert_eq!(cache.capacity(), 3);
        assert!(cache.is_empty());

        let k1 = MathCacheKey::new("x^1", false, dark_ink, 16.0);
        let k2 = MathCacheKey::new("x^2", false, dark_ink, 16.0);
        let k3 = MathCacheKey::new("x^3", false, dark_ink, 16.0);
        let k4 = MathCacheKey::new("x^4", false, dark_ink, 16.0);

        let r1 = cache
            .get_or_render("x^1", false, dark_ink, 16.0)
            .expect("x^1 should render");
        let _r2 = cache
            .get_or_render("x^2", false, dark_ink, 16.0)
            .expect("x^2 should render");
        let _r3 = cache
            .get_or_render("x^3", false, dark_ink, 16.0)
            .expect("x^3 should render");
        assert_eq!(cache.len(), 3);

        // Touch `x^1` so `x^2` becomes the least-recently-used entry, and verify cache hit reuses
        // the exact same `RenderImage` identity (`Arc::ptr_eq`).
        let r1_hit = cache
            .get_or_render("x^1", false, dark_ink, 16.0)
            .expect("x^1 cache hit");
        assert!(Arc::ptr_eq(&r1.image, &r1_hit.image));

        // Inserting `x^4` must evict `x^2` (LRU) while keeping `x^1`, `x^3`, and `x^4`.
        let _r4 = cache
            .get_or_render("x^4", false, dark_ink, 16.0)
            .expect("x^4 should render");
        assert_eq!(cache.len(), 3);
        assert!(cache.contains_key(&k1));
        assert!(!cache.contains_key(&k2), "LRU entry x^2 must be evicted");
        assert!(cache.contains_key(&k3));
        assert!(cache.contains_key(&k4));

        let evicted = cache.drain_evicted_images();
        assert_eq!(evicted.len(), 1, "evicted RenderImage must be queued for GPU atlas drop");
        assert!(cache.drain_evicted_images().is_empty());
    }

    #[test]
    fn wo161_streaming_normalization_and_theme_cache_isolation() {
        assert_eq!(DEFAULT_MATH_CACHE_CAPACITY, 128);

        // Unclosed display math fence mid-stream must NOT claim the block prematurely.
        assert!(!is_closed_display_math_source(Some(
            "$$\n\\frac{-b \\pm \\sqrt{b^2-4ac}}{2a}"
        )));
        assert!(is_closed_display_math_source(Some(
            "$$\n\\frac{-b \\pm \\sqrt{b^2-4ac}}{2a}\n$$"
        )));

        // Streaming `\(...\)`: unclosed prefix yields plain text; closing token triggers
        // normalization and preserves exact bidirectional byte offsets.
        let prefix = r"结果是 \(\Delta\theta_{\text{CW}";
        assert_eq!(
            parse_latex_segments(prefix),
            vec![MathSegment::Text(prefix.into())]
        );
        assert!(normalize_latex_markdown(prefix).is_none());

        let closing_delta = r"}\) 完成";
        assert!(delta_may_affect_latex_math(closing_delta));
        let full = format!("{prefix}{closing_delta}");
        let norm = normalize_latex_markdown(&full).expect(r"\(...\) should normalize to $...$");
        assert_eq!(norm.display, r"结果是 $\Delta\theta_{\text{CW}}$ 完成");

        let suffix_raw_start = full.find(" 完成").unwrap();
        let suffix_raw_end = full.len();
        let mapped = norm.raw_to_display_range(suffix_raw_start..suffix_raw_end);
        assert_eq!(&norm.display[mapped.clone()], " 完成");
        assert_eq!(
            norm.display_to_raw_range(mapped, full.len()),
            suffix_raw_start..suffix_raw_end
        );

        // Single-line `$$...$$` adjacent to prose normalizes into standalone `$$\n...\n$$` block.
        let single_line_display = "推导如下：\n$$x^2 + y^2 = r^2$$\n其中 $r > 0$。";
        let norm_block = normalize_latex_markdown(single_line_display)
            .expect("single-line $$...$$ adjacent to prose should normalize");
        assert!(norm_block.display.contains("\n\n$$\nx^2 + y^2 = r^2\n$$\n\n"));
        assert!(norm_block.display.contains("$r > 0$"));

        // Dark and light theme ink colors map to distinct cache keys and distinct RenderImages.
        let dark_hsla = gpui::Hsla::from(gpui::rgb(ColorPalette::for_mode(ThemeMode::Dark).text));
        let light_hsla = gpui::Hsla::from(gpui::rgb(ColorPalette::for_mode(ThemeMode::Light).text));
        let dark_rgb = hsla_to_rgb8(dark_hsla);
        let light_rgb = hsla_to_rgb8(light_hsla);
        assert_ne!(rgb8_to_hex(dark_rgb), rgb8_to_hex(light_rgb));

        let mut cache = MathRenderCache::new(8);
        let dark_img = cache
            .get_or_render(r"\Delta\theta_{\text{CW}}", false, dark_rgb, 16.0)
            .expect("dark formula");
        let light_img = cache
            .get_or_render(r"\Delta\theta_{\text{CW}}", false, light_rgb, 16.0)
            .expect("light formula");
        assert_eq!(cache.len(), 2);
        assert!(!Arc::ptr_eq(&dark_img.image, &light_img.image));
    }

    #[test]
    fn wo161_blockquote_display_math_parses_without_codeblock_fallback() {
        // 1. Native multi-line blockquote display math: `> $$\n> x^2\n> $$`
        let bq_dollar = "> $$\n> x^2\n> $$";
        assert_eq!(
            parse_latex_segments(bq_dollar),
            vec![
                MathSegment::Text("> ".into()),
                MathSegment::Display {
                    latex: "x^2".into(),
                    raw: "$$\n> x^2\n> $$".into(),
                },
            ]
        );
        // Already canonical multi-line blockquote `math_flow`: no rewrite needed.
        assert!(normalize_latex_markdown(bq_dollar).is_none());

        // `markdown-rs` gives `node_source = Some("$$\n> x^2\n> $$")` with `math.value = "x^2"`.
        let parsed = parse_display_math_source("x^2", Some("$$\n> x^2\n> $$"))
            .expect("blockquote display math must pass DisplayMathPlugin::parse");
        assert_eq!(parsed.latex.as_ref(), "x^2");

        // Nested blockquote `>> $$\n>> x^2\n>> $$` also closes cleanly.
        let nested = parse_display_math_source("x^2", Some("$$\n>> x^2\n>> $$"))
            .expect("nested blockquote display math must pass DisplayMathPlugin::parse");
        assert_eq!(nested.latex.as_ref(), "x^2");

        // Unclosed streaming blockquote display math must stay rejected until closing `> $$`.
        assert!(parse_display_math_source("x^2", Some("$$\n> x^2")).is_none());

        // 2. Bracket display math inside blockquote: `> \[x^2\]` normalizes to `> $$\n> x^2\n> $$`.
        let bq_bracket = r"> \[x^2\]";
        let norm = normalize_latex_markdown(bq_bracket)
            .expect("blockquote \\[x^2\\] should normalize to blockquote $$ fence");
        assert_eq!(norm.display, "> $$\n> x^2\n> $$");
        let node_src = &norm.display[2..];
        let parsed_bracket = parse_display_math_source("x^2", Some(node_src))
            .expect("normalized blockquote \\[x^2\\] must pass DisplayMathPlugin::parse");
        assert_eq!(parsed_bracket.latex.as_ref(), "x^2");
    }

    #[test]
    fn wo161_table_and_list_display_math_preserves_container_structure() {
        // 1. GFM table cell with `$$x$$`: no `\n\n` injected, table remains 3 intact lines.
        let table_double = "| A | B |\n|---|---|\n| 1 | $$x$$ |";
        assert!(
            normalize_latex_markdown(table_double).is_none(),
            "table cell $$x$$ must not inject blank lines that break GFM table"
        );
        let cell_start = table_double.find("$$x$$").unwrap();
        assert_eq!(
            validate_inline_math_slice(table_double, cell_start..cell_start + 5, "x").as_deref(),
            Some("x")
        );

        // 2. GFM table cell with `\[x\]`: downgrades cleanly to inline without breaking table row.
        let table_bracket = "| A | B |\n|---|---|\n| 1 | \\[x\\] |";
        let norm_tbl = normalize_latex_markdown(table_bracket)
            .expect("table cell \\[x\\] should downgrade cleanly to inline math");
        assert_eq!(norm_tbl.display, "| A | B |\n|---|---|\n| 1 | $x$ |");
        assert_eq!(norm_tbl.display.lines().count(), 3);
        let inline_start = norm_tbl.display.find("$x$").unwrap();
        assert_eq!(
            validate_inline_math_slice(&norm_tbl.display, inline_start..inline_start + 3, "x")
                .as_deref(),
            Some("x")
        );
        let tail_raw_start = table_bracket.rfind(" |").unwrap();
        let tail_disp = norm_tbl.raw_to_display_range(tail_raw_start..table_bracket.len());
        assert_eq!(&norm_tbl.display[tail_disp.clone()], " |");
        assert_eq!(
            norm_tbl.display_to_raw_range(tail_disp, table_bracket.len()),
            tail_raw_start..table_bracket.len()
        );

        // 3. List item with `- $$x$$` and `1. \[x^2\]`: stays single-line inside list item.
        let list_double = "- $$x$$";
        assert!(
            normalize_latex_markdown(list_double).is_none(),
            "list item - $$x$$ must not inject blank lines that split the list item"
        );
        let list_start = list_double.find("$$x$$").unwrap();
        assert_eq!(
            validate_inline_math_slice(list_double, list_start..list_start + 5, "x").as_deref(),
            Some("x")
        );

        let list_bracket = "1. \\[x^2\\]";
        let norm_list = normalize_latex_markdown(list_bracket)
            .expect("list item \\[x^2\\] should downgrade cleanly to inline math");
        assert_eq!(norm_list.display, "1. $x^2$");
        assert!(!norm_list.display.contains('\n'));

        // 4. Standalone display math containing `|` (e.g. `$$|x| = 1$$`) is NOT treated as a table.
        let abs_display = "$$|x| = 1$$";
        let norm_abs = normalize_latex_markdown(abs_display)
            .expect("standalone $$|x| = 1$$ must still normalize to display block");
        assert_eq!(norm_abs.display, "$$\n|x| = 1\n$$");
    }

    #[test]
    fn wo161_paren_inline_math_roundtrips_past_single_dollar_heuristics() {
        let cases = [
            (r"第2\(x\)", "x", "第2", ""),
            (r"2\(n\)+1", "n", "2", "+1"),
            (r"距离 100\(m\)", "m", "距离 100", ""),
            (r"\(ABC\)d", "ABC", "", "d"),
        ];

        for (raw, expected_latex, prefix, suffix) in cases {
            let norm = normalize_latex_markdown(raw)
                .unwrap_or_else(|| panic!("{raw} must normalize cleanly"));
            let math_raw_start = prefix.len();
            let math_raw_end = raw.len() - suffix.len();
            let math_disp_range = norm.raw_to_display_range(math_raw_start..math_raw_end);
            let disp_slice = &norm.display[math_disp_range.clone()];

            // Must emit `$$...$$` so `validate_inline_math_slice` never degrades it into literal `$x$`.
            assert!(
                disp_slice.starts_with("$$") && disp_slice.ends_with("$$"),
                "{raw}: expected double-dollar inline token, got {disp_slice:?}"
            );
            assert_eq!(
                validate_inline_math_slice(&norm.display, math_disp_range.clone(), expected_latex)
                    .as_deref(),
                Some(expected_latex),
                "{raw}: normalized display {0:?} must pass InlineMathPlugin validation",
                norm.display
            );

            // Exact bidirectional offset mapping across prefix, formula, and suffix.
            assert_eq!(
                norm.display_to_raw_range(math_disp_range, raw.len()),
                math_raw_start..math_raw_end,
                "{raw}: formula display->raw offset mismatch"
            );
            if !prefix.is_empty() {
                let p_disp = norm.raw_to_display_range(0..prefix.len());
                assert_eq!(&norm.display[p_disp.clone()], prefix);
                assert_eq!(norm.display_to_raw_range(p_disp, raw.len()), 0..prefix.len());
            }
            if !suffix.is_empty() {
                let s_raw_start = raw.len() - suffix.len();
                let s_disp = norm.raw_to_display_range(s_raw_start..raw.len());
                assert_eq!(&norm.display[s_disp.clone()], suffix);
                assert_eq!(
                    norm.display_to_raw_range(s_disp, raw.len()),
                    s_raw_start..raw.len()
                );
            }
        }

        // Unparseable LaTeX inside `\(...\)` must NEVER be rewritten into corrupted literal `$...$`.
        let invalid_paren = r"第2\(\definitelyNotARealLatexCommand{1}\)";
        assert!(
            normalize_latex_markdown(invalid_paren).is_none(),
            "unparseable \\(...\\) must remain untouched verbatim"
        );
    }

    #[test]
    fn wo172_repro_block_and_inline_cjk_formulas_parse_normalize_and_rasterize() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let font = stix_math_font().expect("STIX Two Math must load");
        let cjk_family = rich_markdown::resolved_svg_cjk_font_family();
        assert!(
            !cjk_family.is_empty(),
            "resolved system CJK font family must not be empty"
        );

        let block_cases = [
            (
                "incremental_step",
                r"\text{增量}_i = (\min(L, lv_i) - lv_{i-1}) \times m_i",
                1usize,
            ),
            (
                "overflow_increment",
                r"\text{超档增量} = (L - lv_k) \times m_k",
                1usize,
            ),
            (
                "converted_mana_cap",
                r"\text{转换后理论魔力上限} = \max(1, \text{累加总魔力})",
                2usize,
            ),
        ];

        for (name, latex, expected_placeholders) in block_cases {
            let single_line_md = format!("$${latex}$$");
            assert!(
                may_contain_latex_math(&single_line_md),
                "{name}: fast-path detector must accept block CJK math"
            );
            assert!(
                is_parseable_latex(latex),
                "{name}: is_parseable_latex must accept CJK formula"
            );
            let spans = scan_latex_math_spans(&single_line_md);
            assert_eq!(spans.len(), 1, "{name}: should scan one display span");
            assert_eq!(spans[0].kind, MathKind::Display);
            assert_eq!(spans[0].latex, latex);

            let norm = normalize_latex_markdown(&single_line_md)
                .unwrap_or_else(|| panic!("{name}: single-line $$...$$ must normalize"));
            assert_eq!(norm.display, format!("$$\n{latex}\n$$"));
            let parsed = parse_display_math_source(latex, Some(&norm.display))
                .unwrap_or_else(|| panic!("{name}: DisplayMathPlugin must accept CJK block"));
            assert_eq!(parsed.latex.as_ref(), latex);

            let em_half_pt = ((16.0 * DISPLAY_OPTICAL_SCALE) * 2.0).round() as i64;
            let svg_doc = build_cjk_hybrid_svg(
                latex,
                font,
                true,
                dark_ink,
                Dim::ratio(em_half_pt, 2),
                em_half_pt as f32 / 2.0,
                None,
            )
            .unwrap_or_else(|e| panic!("{name}: hybrid svg build failed: {e}"));
            assert_eq!(
                svg_doc.replaced_count, expected_placeholders,
                "{name}: every CJK placeholder rect must be replaced with <text>"
            );
            assert!(
                svg_doc.svg.contains("<text "),
                "{name}: hybrid svg must emit <text> elements for CJK"
            );
            assert!(
                svg_doc.svg.contains(&escape_xml_text(cjk_family)),
                "{name}: hybrid svg must reference resolved system CJK font family"
            );
            assert!(
                !svg_doc.svg.contains("fill=\"#fe"),
                "{name}: no placeholder marker color may remain in patched svg"
            );

            let rendered = rasterize_latex_to_render_image(latex, true, dark_ink, 16.0)
                .unwrap_or_else(|e| panic!("{name}: hybrid rasterization failed: {e}"));
            assert_valid_bgra_render_image(&rendered, dark_ink, name);
        }

        // Inline CJK formula: `$\text{初始魔力} = m_0$` and `\(\text{初始魔力} = m_0\)`.
        let inline_latex = r"\text{初始魔力} = m_0";
        let inline_md = format!("角色初始属性满足 ${inline_latex}$，随后按档位累加。");
        assert!(may_contain_latex_math(&inline_md));
        assert!(is_parseable_latex(inline_latex));
        let inline_spans = scan_latex_math_spans(&inline_md);
        assert_eq!(inline_spans.len(), 1);
        assert_eq!(inline_spans[0].kind, MathKind::Inline);
        assert_eq!(inline_spans[0].latex, inline_latex);
        assert!(
            normalize_latex_markdown(&inline_md).is_none(),
            "clean inline $...$ CJK formula needs no normalization rewrite"
        );
        assert_eq!(
            validate_inline_math_slice(&inline_md, inline_spans[0].range.clone(), inline_latex)
                .as_deref(),
            Some(inline_latex)
        );

        let inline_paren_md = format!(r"角色初始属性满足 \({inline_latex}\)。");
        let norm_paren = normalize_latex_markdown(&inline_paren_md)
            .expect(r"inline \(...\) CJK formula should normalize to $...$");
        assert_eq!(norm_paren.display, format!("角色初始属性满足 ${inline_latex}$。"));

        let inline_rendered = rasterize_latex_to_render_image(inline_latex, false, dark_ink, 16.0)
            .expect("inline CJK formula must rasterize");
        assert_valid_bgra_render_image(&inline_rendered, dark_ink, "inline_initial_mana");
    }

    #[test]
    fn wo172_cjk_formulas_dark_light_themes_and_lru_cache_isolation() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let light_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Light).text);
        // Non-grayscale accent specifically catches any R<->B channel swap in the resvg path.
        let accent_ink = (220u8, 120u8, 40u8);
        assert_ne!(rgb8_to_hex(dark_ink), rgb8_to_hex(light_ink));

        let cases = [
            (
                "block_increment",
                r"\text{增量}_i = (\min(L, lv_i) - lv_{i-1}) \times m_i",
                true,
            ),
            (
                "block_overflow",
                r"\text{超档增量} = (L - lv_k) \times m_k",
                true,
            ),
            (
                "block_mana_cap",
                r"\text{转换后理论魔力上限} = \max(1, \text{累加总魔力})",
                true,
            ),
            ("inline_initial", r"\text{初始魔力} = m_0", false),
        ];

        for (name, latex, display_mode) in cases {
            for (theme_name, rgb) in [
                ("dark", dark_ink),
                ("light", light_ink),
                ("accent", accent_ink),
            ] {
                let rendered = rasterize_latex_to_render_image(latex, display_mode, rgb, 16.0)
                    .unwrap_or_else(|e| panic!("{name}/{theme_name} failed: {e}"));
                assert_valid_bgra_render_image(&rendered, rgb, &format!("{name}/{theme_name}"));
            }
        }

        let mut cache = MathRenderCache::new(8);
        let formula = r"\text{转换后理论魔力上限} = \max(1, \text{累加总魔力})";
        let dark_img = cache
            .get_or_render(formula, true, dark_ink, 16.0)
            .expect("dark CJK formula cached");
        let dark_hit = cache
            .get_or_render(formula, true, dark_ink, 16.0)
            .expect("dark CJK formula cache hit");
        let light_img = cache
            .get_or_render(formula, true, light_ink, 16.0)
            .expect("light CJK formula cached");
        assert!(Arc::ptr_eq(&dark_img.image, &dark_hit.image));
        assert!(!Arc::ptr_eq(&dark_img.image, &light_img.image));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn wo172_cjk_xml_special_chars_escaped_safely_without_injection() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let font = stix_math_font().expect("STIX Two Math must load");

        let cases = [
            (
                "escaped_amp_and_angles",
                r#"\text{魔力 < 上限 \& 增量 > 0}"#,
                "魔力 &lt; 上限 &amp; 增量 &gt; 0",
            ),
            (
                "raw_amp_quotes_and_tag_payload",
                r#"\text{状态 <script>"A" & 'B'</script>} = 1"#,
                "状态 &lt;script&gt;&quot;A&quot; &amp; &apos;B&apos;&lt;/script&gt;",
            ),
        ];

        for (name, latex, expected_escaped) in cases {
            assert!(
                is_parseable_latex(latex),
                "{name}: formula with XML special chars in CJK text must be parseable"
            );
            let em_half_pt = ((16.0 * DISPLAY_OPTICAL_SCALE) * 2.0).round() as i64;
            let svg_doc = build_cjk_hybrid_svg(
                latex,
                font,
                true,
                dark_ink,
                Dim::ratio(em_half_pt, 2),
                em_half_pt as f32 / 2.0,
                None,
            )
            .unwrap_or_else(|e| panic!("{name}: hybrid svg build failed: {e}"));
            assert_eq!(svg_doc.replaced_count, 1);
            assert!(
                svg_doc.svg.contains(expected_escaped),
                "{name}: expected escaped XML text {expected_escaped:?} in svg:\n{}",
                svg_doc.svg
            );
            assert!(
                !svg_doc.svg.contains("<script>"),
                "{name}: raw unescaped <script> tag must never appear in svg"
            );

            let rendered = rasterize_latex_to_render_image(latex, true, dark_ink, 16.0)
                .unwrap_or_else(|e| panic!("{name}: rasterization failed: {e}"));
            assert_valid_bgra_render_image(&rendered, dark_ink, name);
        }
    }

    #[test]
    fn wo172_cjk_text_command_variants_bare_cjk_and_tex_layout_structures() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let font = stix_math_font().expect("STIX Two Math must load");

        let rich_variants = concat!(
            r"\textrm{正体} + \textbf{粗体} + \textit{斜体} + \mathrm{数学体} ",
            r"+ \operatorname{中文算子}(x) + \mbox{盒装} + 裸露中文"
        );
        assert!(is_parseable_latex(rich_variants));

        let em_half_pt = ((16.0 * DISPLAY_OPTICAL_SCALE) * 2.0).round() as i64;
        let svg_doc = build_cjk_hybrid_svg(
            rich_variants,
            font,
            true,
            dark_ink,
            Dim::ratio(em_half_pt, 2),
            em_half_pt as f32 / 2.0,
            None,
        )
        .expect("all CJK text command variants + bare CJK must build svg");
        assert_eq!(svg_doc.replaced_count, 7);
        assert!(
            svg_doc.svg.contains(r#"font-weight="700""#),
            "\\textbf CJK must preserve bold font weight"
        );
        assert!(
            svg_doc.svg.contains(r#"font-style="italic""#),
            "\\textit CJK must preserve italic font style"
        );

        let rendered_variants =
            rasterize_latex_to_render_image(rich_variants, true, dark_ink, 16.0)
                .expect("all CJK text command variants must rasterize");
        assert_valid_bgra_render_image(&rendered_variants, dark_ink, "cjk_text_variants");

        // Complex TeX structures with CJK: fractions, stretchy delimiters, scripts, and limits.
        let complex_cases = [
            (
                "fraction_with_stretchy_parens",
                r"\left(\frac{\text{累加总魔力}}{\text{初始魔力}}\right) + \operatorname*{中文极限}_{i=1} x_i",
            ),
            ("bare_cjk_scripts", r"增量_i = \frac{分子}{分母} + x_{\text{上限}}^{\text{权重}}"),
        ];
        for (name, latex) in complex_cases {
            assert!(is_parseable_latex(latex), "{name} must parse");
            let rendered = rasterize_latex_to_render_image(latex, true, dark_ink, 16.0)
                .unwrap_or_else(|e| panic!("{name} must rasterize: {e}"));
            assert_valid_bgra_render_image(&rendered, dark_ink, name);
        }

        // Genuinely invalid LaTeX commands containing CJK must still fail cleanly.
        assert!(!is_parseable_latex(r"\definitelyNotARealLatexCommand{中文}"));
        assert!(
            rasterize_latex_to_render_image(
                r"\definitelyNotARealLatexCommand{中文}",
                true,
                dark_ink,
                16.0
            )
            .is_err()
        );
        assert!(!is_parseable_latex(
            r"\text{中文 \definitelyNotARealLatexCommand{1}}"
        ));
    }

    #[test]
    fn wo172_pure_ascii_and_stix_formulas_stay_on_fast_path_unaffected() {
        let dark_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Dark).text);
        let light_ink = palette_rgb(ColorPalette::for_mode(ThemeMode::Light).text);
        let font = stix_math_font().expect("STIX Two Math must load");

        let fast_path_formulas = [
            (r"\Delta\theta_{\text{CW}}", false),
            (r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}", true),
            (r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}", true),
            ("α + β = γ", false),
        ];

        for (latex, display_mode) in fast_path_formulas {
            assert!(
                !formula_has_non_stix_chars(latex, font),
                "STIX-supported formula must remain on zero-overhead render_png fast path: {latex}"
            );
            assert!(is_parseable_latex(latex));
            for rgb in [dark_ink, light_ink] {
                let rendered = rasterize_latex_to_render_image(latex, display_mode, rgb, 16.0)
                    .unwrap_or_else(|e| panic!("fast-path formula {latex} failed: {e}"));
                assert_valid_bgra_render_image(&rendered, rgb, latex);
            }
        }

        // CJK formulas are positively routed to the hybrid path.
        assert!(formula_has_non_stix_chars(r"\text{增量}_i", font));
        assert!(formula_has_non_stix_chars(r"\text{初始魔力} = m_0", font));
        assert!(formula_has_non_stix_chars("裸露中文", font));
    }
}
