//! Desktop Typora-class immersive expanded Markdown composer (`WO-189`).
//!
//! Shares a single draft source of truth (`WorkbenchStore` active draft key, attachments,
//! annotations, references, confirmed slash command, and inline `/skill` jade-cyan tokens)
//! with the compact composer dock while offering three distraction-free modes:
//! - [`ExpandedEditorMode::Write`]: centered 780–820px reading-width canvas with large comfortable
//!   typography (`15.5px`), natural `Enter` newlines, `Ctrl+Enter` (`Cmd+Enter`) send, and
//!   `Ctrl+B` / `Ctrl+I` / `Ctrl+K` Markdown formatting shortcuts.
//! - [`ExpandedEditorMode::Split`]: wide dual-pane live preview (`min(vw - 80, 1240px)`) with
//!   Markdown source on the left and the full Pocket4D `TextView` + `rich_markdown` renderer on
//!   the right.
//! - [`ExpandedEditorMode::Preview`]: centered final reading preview of the outgoing message.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, Hsla, Image, InteractiveElement, IntoElement,
    MouseButton, ObjectFit, ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement,
    Styled, StyledImage as _, Task, WeakEntity, Window, div, prelude::FluentBuilder as _, px, rgb,
    svg,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::text::{RangeHighlight, TextView, TextViewState};
use gpui_component::tooltip::Tooltip;
use gpui_kit_assets::IconName;
use workbench_core::model::{
    DraftAnnotation, DraftInlineToken, FilePathAttachment, HarnessKind, ImageAttachment,
    ModelOption, ThinkingLevel, ThreadReference, find_user_message_skill_highlight_ranges,
};
use workbench_core::theme::ThemeMode;

use crate::composer::{
    COMPOSER_MODEL_POPOVER_MAX_WIDTH, COMPOSER_MODEL_POPOVER_WIDTH,
    COMPOSER_THINKING_POPOVER_MAX_WIDTH, COMPOSER_THINKING_POPOVER_WIDTH, ComposerHandoffState,
    ComposerPasteGuardGlobal, ComposerPopupMenu, ComposerPrimaryAction,
    ComposerQueuedMessagesState, DraggedThreadRef, mention, render_composer_paste_guard_banner,
    render_model_popover, render_thinking_popover, slash,
};
use crate::layout::WorkbenchShell;
use crate::theme::GpuiTheme;
use crate::thread::annotations::{format_user_message_markdown, partition_quotes_and_noted_annotations};
use crate::thread::math;
use crate::thread::rich_markdown::{self, SharedSingleTildeEscapeMap};

/// Tooltip shown on the compact composer top-right `Maximize2` expand trigger (`WO-189`).
#[cfg(target_os = "macos")]
pub const COMPOSER_EXPAND_TOOLTIP: &str = "展开写作 Cmd+Shift+E";
#[cfg(not(target_os = "macos"))]
pub const COMPOSER_EXPAND_TOOLTIP: &str = "展开写作 Ctrl+Shift+E";

/// Tooltip shown on the expanded composer top-right `Minimize2` collapse trigger (`WO-189`).
#[cfg(target_os = "macos")]
pub const COMPOSER_COLLAPSE_TOOLTIP: &str = "收起并保留草稿 (Esc / Cmd+Shift+E)";
#[cfg(not(target_os = "macos"))]
pub const COMPOSER_COLLAPSE_TOOLTIP: &str = "收起并保留草稿 (Esc / Ctrl+Shift+E)";

/// Send button shortcut badge inside the expanded composer footer (`WO-189`).
#[cfg(target_os = "macos")]
pub const EXPANDED_SEND_SHORTCUT_LABEL: &str = "Cmd+↵ 发送";
#[cfg(not(target_os = "macos"))]
pub const EXPANDED_SEND_SHORTCUT_LABEL: &str = "Ctrl+↵ 发送";

/// Writing placeholder displayed inside the expanded Markdown canvas.
pub const EXPANDED_COMPOSER_PLACEHOLDER: &str =
    "在此畅写 Markdown 长文… 普通 Enter 自然换行，按 Ctrl+Enter 发送，键入 / 插入 Skill";

/// Three view modes for the desktop expanded composer (`WO-189`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExpandedEditorMode {
    /// Centered Typora-like distraction-free Markdown writing canvas (default).
    #[default]
    Write,
    /// Dual-pane side-by-side Markdown source + live rendered preview.
    Split,
    /// Centered pure rendered preview of the final outgoing message.
    Preview,
}

impl ExpandedEditorMode {
    pub const ALL: [Self; 3] = [Self::Write, Self::Split, Self::Preview];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Write => "写作",
            Self::Split => "双栏预览",
            Self::Preview => "纯预览",
        }
    }

    pub const fn icon(self) -> IconName {
        match self {
            Self::Write => IconName::Pencil,
            Self::Split => IconName::Columns2,
            Self::Preview => IconName::Eye,
        }
    }

    pub const fn shows_editor(self) -> bool {
        matches!(self, Self::Write | Self::Split)
    }

    pub const fn shows_preview(self) -> bool {
        matches!(self, Self::Split | Self::Preview)
    }

    #[cfg(test)]
    pub const fn next(self) -> Self {
        match self {
            Self::Write => Self::Split,
            Self::Split => Self::Preview,
            Self::Preview => Self::Write,
        }
    }
}

/// Real-time character & line count statistics displayed in the expanded footer (`WO-189`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExpandedDraftStats {
    /// Non-whitespace character count (matching the WO-189 design preview).
    pub char_count: usize,
    /// Line count (`0` for empty text, otherwise `\n` count + 1).
    pub line_count: usize,
    /// Whether the draft text is empty or whitespace-only.
    pub is_empty: bool,
}

impl ExpandedDraftStats {
    pub fn format_label(self) -> String {
        format!("{} 字 · {} 行", self.char_count, self.line_count)
    }
}

/// Pure function computing character and line statistics for a Markdown draft (`WO-189`).
pub fn compute_draft_stats(text: &str) -> ExpandedDraftStats {
    let char_count = text.chars().filter(|c| !c.is_whitespace()).count();
    let line_count = if text.is_empty() {
        0
    } else {
        text.split('\n').count()
    };
    ExpandedDraftStats {
        char_count,
        line_count,
        is_empty: text.trim().is_empty(),
    }
}

/// Pure submission decision for Enter / Ctrl+Enter inside the expanded writing canvas (`WO-189`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandedEnterAction {
    /// Active IME composition: never intercept or submit.
    PassThroughIme,
    /// Autocomplete or composer popup is open: let overlay own Enter.
    ConsumeForOverlay,
    /// Plain `Enter` or `Shift+Enter`: insert newline naturally (never misfire send).
    InsertNewline,
    /// `Ctrl+Enter` (`Cmd+Enter` on macOS) with submittable draft: submit and collapse.
    Submit,
    /// `Ctrl+Enter` (`Cmd+Enter` on macOS) with empty draft: no-op.
    Noop,
}

/// Returns `true` when composer `/` and `@` autocomplete menus must be short-circuited
/// because the expanded composer is open in read-only [`ExpandedEditorMode::Preview`] (`WO-189` R-1 P2-1).
pub const fn should_suppress_composer_autocomplete(
    expanded_open: bool,
    mode: ExpandedEditorMode,
) -> bool {
    expanded_open && matches!(mode, ExpandedEditorMode::Preview)
}

/// Decides whether shell capture-phase `Ctrl+Enter` (`Cmd+Enter` on macOS) should directly submit
/// from the expanded composer (`WO-189` R-1 P1-2):
/// - In [`ExpandedEditorMode::Preview`], the textarea element is unmounted (its `FocusHandle` may
///   still report `is_focused(window) == true`), so `Ctrl+Enter` MUST submit unconditionally once
///   no composer picker menu is open.
/// - In `Write` / `Split`, capture-phase submission only handles the fallback case where focus is
///   outside the expanded textarea (avoiding double submission with `InputEvent::PressEnter`).
pub const fn should_capture_expanded_ctrl_enter(
    expanded_open: bool,
    mode: ExpandedEditorMode,
    expanded_textarea_focused: bool,
    composer_menu_open: bool,
    autocomplete_open: bool,
) -> bool {
    if !expanded_open || composer_menu_open {
        return false;
    }
    if matches!(mode, ExpandedEditorMode::Preview) {
        true
    } else {
        !expanded_textarea_focused && !autocomplete_open
    }
}

/// Resolves the mode that should be active when opening the expanded composer (`WO-189` R-1 P1-1):
/// opening always ensures an editable mode (`Preview` resets back to `Write`) so focus is never
/// stranded on the hidden compact composer textarea.
pub const fn normalize_mode_on_expand_open(mode: ExpandedEditorMode) -> ExpandedEditorMode {
    match mode {
        ExpandedEditorMode::Preview => ExpandedEditorMode::Write,
        other => other,
    }
}

/// Decides how `Enter` / `Shift+Enter` / `Ctrl+Enter` behaves inside the expanded composer (`WO-189`).
///
/// Key guarantee: plain `Enter` ALWAYS inserts a newline in expanded mode; only `Ctrl+Enter`
/// (`Cmd+Enter` on macOS, i.e. `secondary && !shift`) submits the draft.
pub const fn decide_expanded_enter_action(
    is_composing: bool,
    secondary: bool,
    shift: bool,
    autocomplete_open: bool,
    menu_open: bool,
    has_submittable_draft: bool,
) -> ExpandedEnterAction {
    if is_composing {
        return ExpandedEnterAction::PassThroughIme;
    }
    if autocomplete_open || menu_open {
        return ExpandedEnterAction::ConsumeForOverlay;
    }
    if secondary && !shift {
        if has_submittable_draft {
            ExpandedEnterAction::Submit
        } else {
            ExpandedEnterAction::Noop
        }
    } else {
        ExpandedEnterAction::InsertNewline
    }
}

/// Computes the centered paper canvas `(width, height)` in DIP for the given viewport and mode.
///
/// - Height: ~`82%` of viewport height, clamped to keep comfortable margins.
/// - Width: `780–820px` optimal reading measure in `Write` / `Preview`, expanding to
///   `min(vw - 80, 1240px)` in `Split` live-preview mode.
pub fn compute_expanded_canvas_size(vw: f32, vh: f32, mode: ExpandedEditorMode) -> (f32, f32) {
    let max_h = (vh - 44.0).max(320.0);
    let height = (vh * 0.82).clamp(440.0_f32.min(max_h), max_h).round();
    let max_w = (vw - 40.0).max(360.0);
    let width = match mode {
        ExpandedEditorMode::Write | ExpandedEditorMode::Preview => {
            (vw - 64.0).clamp(460.0_f32.min(max_w), 820.0).min(max_w)
        }
        ExpandedEditorMode::Split => (vw - 80.0).clamp(640.0_f32.min(max_w), 1240.0).min(max_w),
    }
    .round();
    (width, height)
}

/// Markdown toolbar actions supported by the expanded writing canvas (`WO-189`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkdownFormatAction {
    /// Cycle heading level `# ` → `## ` → `### ` → plain text on current line(s).
    Heading,
    /// Wrap selection or insert `**加粗重点**` (`Ctrl+B`).
    Bold,
    /// Wrap selection or insert `*斜体说明*` (`Ctrl+I`).
    Italic,
    /// Wrap selection or insert `[链接标题](https://)` (`Ctrl+K`).
    Link,
    /// Wrap selection or insert `` `code` ``.
    InlineCode,
    /// Wrap selection or insert fenced code block.
    CodeBlock,
    /// Toggle unordered list `- ` prefix on current line(s).
    BulletList,
    /// Toggle blockquote `> ` prefix on current line(s).
    Quote,
    /// Insert GFM Markdown table snippet.
    Table,
}

/// Result of a pure Markdown toolbar transformation (`WO-189`), including byte edit metadata so
/// callers can keep in-place `/skill` `InlineToken` spans synchronized without data loss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownEditResult {
    pub text: String,
    pub selection: Range<usize>,
    pub edit_range: Range<usize>,
    pub replacement_len: usize,
}

fn clamp_char_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn normalize_selection(text: &str, selection: Range<usize>) -> Range<usize> {
    let a = clamp_char_boundary(text, selection.start);
    let b = clamp_char_boundary(text, selection.end);
    if a <= b { a..b } else { b..a }
}

fn wrap_or_insert(
    text: &str,
    sel: Range<usize>,
    prefix: &str,
    suffix: &str,
    placeholder: &str,
) -> MarkdownEditResult {
    let selected = &text[sel.clone()];
    let inner = if selected.is_empty() {
        placeholder
    } else {
        selected
    };
    let replacement = format!("{prefix}{inner}{suffix}");
    let mut next = String::with_capacity(text.len() - sel.len() + replacement.len());
    next.push_str(&text[..sel.start]);
    next.push_str(&replacement);
    next.push_str(&text[sel.end..]);

    let next_sel_start = sel.start + prefix.len();
    let next_sel_end = next_sel_start + inner.len();
    MarkdownEditResult {
        text: next,
        selection: next_sel_start..next_sel_end,
        edit_range: sel,
        replacement_len: replacement.len(),
    }
}

fn transform_lines(
    text: &str,
    sel: Range<usize>,
    mut transform: impl FnMut(&str) -> String,
) -> MarkdownEditResult {
    let line_start = text[..sel.start]
        .rfind('\n')
        .map_or(0, |pos| pos + 1);
    let end_probe = if sel.end > sel.start && text[..sel.end].ends_with('\n') {
        sel.end.saturating_sub(1)
    } else {
        sel.end
    };
    let line_end = text[end_probe..]
        .find('\n')
        .map_or(text.len(), |off| end_probe + off);
    let block = &text[line_start..line_end];

    let transformed_lines: Vec<String> = block.split('\n').map(&mut transform).collect();
    let replacement = transformed_lines.join("\n");

    let mut next = String::with_capacity(text.len() - block.len() + replacement.len());
    next.push_str(&text[..line_start]);
    next.push_str(&replacement);
    next.push_str(&text[line_end..]);

    let next_sel = if sel.is_empty() {
        let delta = replacement.len() as isize - block.len() as isize;
        let caret = sel
            .start
            .saturating_add_signed(delta)
            .clamp(line_start, line_start + replacement.len());
        let caret = clamp_char_boundary(&next, caret);
        caret..caret
    } else {
        line_start..(line_start + replacement.len())
    };

    MarkdownEditResult {
        text: next,
        selection: next_sel,
        edit_range: line_start..line_end,
        replacement_len: replacement.len(),
    }
}

/// Applies a Markdown toolbar wrap/insert/prefix operation at `selection` (byte offsets) (`WO-189`).
///
/// Pure and UTF-8 safe: handles both non-empty selections (smart wrap/transform) and collapsed
/// carets (template insertion with placeholder selected for immediate overtyping).
pub fn apply_markdown_format(
    text: &str,
    selection: Range<usize>,
    action: MarkdownFormatAction,
) -> MarkdownEditResult {
    let sel = normalize_selection(text, selection);
    match action {
        MarkdownFormatAction::Heading => transform_lines(text, sel, |line| {
            if let Some(rest) = line.strip_prefix("### ") {
                rest.to_string()
            } else if let Some(rest) = line.strip_prefix("## ") {
                format!("### {rest}")
            } else if let Some(rest) = line.strip_prefix("# ") {
                format!("## {rest}")
            } else if line.trim().is_empty() {
                "# 标题".to_string()
            } else {
                format!("# {line}")
            }
        }),
        MarkdownFormatAction::Bold => wrap_or_insert(text, sel, "**", "**", "加粗重点"),
        MarkdownFormatAction::Italic => wrap_or_insert(text, sel, "*", "*", "斜体说明"),
        MarkdownFormatAction::Link => {
            let selected = &text[sel.clone()];
            let (label, select_url) = if selected.is_empty() {
                ("链接标题", false)
            } else {
                (selected, true)
            };
            let url = "https://";
            let replacement = format!("[{label}]({url})");
            let mut next = String::with_capacity(text.len() - sel.len() + replacement.len());
            next.push_str(&text[..sel.start]);
            next.push_str(&replacement);
            next.push_str(&text[sel.end..]);
            let next_sel = if select_url {
                let url_start = sel.start + 1 + label.len() + 2;
                url_start..(url_start + url.len())
            } else {
                let label_start = sel.start + 1;
                label_start..(label_start + label.len())
            };
            MarkdownEditResult {
                text: next,
                selection: next_sel,
                edit_range: sel,
                replacement_len: replacement.len(),
            }
        }
        MarkdownFormatAction::InlineCode => wrap_or_insert(text, sel, "`", "`", "code"),
        MarkdownFormatAction::CodeBlock => {
            let selected = &text[sel.clone()];
            let inner = if selected.is_empty() {
                "// 在此编写代码"
            } else {
                selected
            };
            let lead = if sel.start > 0 && !text[..sel.start].ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let trail = if sel.end < text.len() && !text[sel.end..].starts_with('\n') {
                "\n"
            } else {
                ""
            };
            let replacement = format!("{lead}```\n{inner}\n```{trail}");
            let mut next = String::with_capacity(text.len() - sel.len() + replacement.len());
            next.push_str(&text[..sel.start]);
            next.push_str(&replacement);
            next.push_str(&text[sel.end..]);
            let inner_start = sel.start + lead.len() + 4;
            let inner_end = inner_start + inner.len();
            MarkdownEditResult {
                text: next,
                selection: inner_start..inner_end,
                edit_range: sel,
                replacement_len: replacement.len(),
            }
        }
        MarkdownFormatAction::BulletList => {
            let line_start = text[..sel.start].rfind('\n').map_or(0, |pos| pos + 1);
            let end_probe = if sel.end > sel.start && text[..sel.end].ends_with('\n') {
                sel.end.saturating_sub(1)
            } else {
                sel.end
            };
            let line_end = text[end_probe..]
                .find('\n')
                .map_or(text.len(), |off| end_probe + off);
            let all_prefixed = text[line_start..line_end]
                .split('\n')
                .all(|l| l.starts_with("- "));
            transform_lines(text, sel, |line| {
                if all_prefixed {
                    line.strip_prefix("- ").unwrap_or(line).to_string()
                } else if line.starts_with("- ") {
                    line.to_string()
                } else {
                    format!("- {line}")
                }
            })
        }
        MarkdownFormatAction::Quote => {
            let line_start = text[..sel.start].rfind('\n').map_or(0, |pos| pos + 1);
            let end_probe = if sel.end > sel.start && text[..sel.end].ends_with('\n') {
                sel.end.saturating_sub(1)
            } else {
                sel.end
            };
            let line_end = text[end_probe..]
                .find('\n')
                .map_or(text.len(), |off| end_probe + off);
            let all_prefixed = text[line_start..line_end]
                .split('\n')
                .all(|l| l.starts_with("> "));
            transform_lines(text, sel, |line| {
                if all_prefixed {
                    line.strip_prefix("> ").unwrap_or(line).to_string()
                } else if line.starts_with("> ") {
                    line.to_string()
                } else {
                    format!("> {line}")
                }
            })
        }
        MarkdownFormatAction::Table => {
            let selected = text[sel.clone()].trim();
            let lead = if sel.start == 0 {
                ""
            } else if text[..sel.start].ends_with("\n\n") {
                ""
            } else if text[..sel.start].ends_with('\n') {
                "\n"
            } else {
                "\n\n"
            };
            let first_cell = if selected.is_empty() {
                "示例项"
            } else {
                selected
            };
            let replacement = format!(
                "{lead}| 列 1 | 列 2 | 列 3 |\n| --- | --- | --- |\n| {first_cell} | 说明 | 状态 |\n"
            );
            let mut next = String::with_capacity(text.len() - sel.len() + replacement.len());
            next.push_str(&text[..sel.start]);
            next.push_str(&replacement);
            next.push_str(&text[sel.end..]);
            let caret = sel.start + replacement.len();
            MarkdownEditResult {
                text: next,
                selection: caret..caret,
                edit_range: sel,
                replacement_len: replacement.len(),
            }
        }
    }
}

/// Live state owned by `WorkbenchShell` for the desktop expanded Markdown composer (`WO-189`).
pub struct ExpandedComposerState {
    pub open: bool,
    pub mode: ExpandedEditorMode,
    pub textarea: Entity<TextareaState>,
    pub preview_text_view: Entity<TextViewState>,
    pub preview_scroll: ScrollHandle,
    pub preview_single_tilde_escapes: SharedSingleTildeEscapeMap,
    pub preview_last_source: String,
    pub preview_last_skills_sig: u64,
    pub preview_last_dark: Option<bool>,
    /// Re-entrancy guard while mirroring text/tokens between compact and expanded textareas.
    pub syncing: bool,
    pub image_picker_task: Option<Task<()>>,
}

impl ExpandedComposerState {
    pub fn new(window: &mut Window, cx: &mut App) -> Self {
        let textarea = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(EXPANDED_COMPOSER_PLACEHOLDER)
                .submit_on_enter(false)
        });
        let preview_text_view = cx.new(|cx| {
            TextViewState::markdown("", cx)
                .selectable(true)
                .hit_testable(true)
        });
        Self {
            open: false,
            mode: ExpandedEditorMode::Write,
            textarea,
            preview_text_view,
            preview_scroll: ScrollHandle::new(),
            preview_single_tilde_escapes: SharedSingleTildeEscapeMap::default(),
            preview_last_source: String::new(),
            preview_last_skills_sig: 0,
            preview_last_dark: None,
            syncing: false,
            image_picker_task: None,
        }
    }

    /// Synchronizes `preview_text_view` with the live Markdown draft and applies jade-cyan
    /// `/skill` range highlights using the exact same pipeline as transcript user messages.
    pub fn sync_preview(
        &mut self,
        raw_text: &str,
        inline_tokens: &[DraftInlineToken],
        discovered_skill_names: &BTreeSet<String>,
        is_remote: bool,
        theme: &GpuiTheme,
        cx: &mut App,
    ) {
        if !self.open || !self.mode.shows_preview() {
            return;
        }
        let mut known_skills = BTreeSet::new();
        if !is_remote {
            known_skills.extend(discovered_skill_names.iter().cloned());
            for tok in inline_tokens {
                let trimmed = tok.text.trim().trim_start_matches('/');
                if !trimmed.is_empty() {
                    known_skills.insert(trimmed.to_ascii_lowercase());
                }
            }
        }
        let skills_sig = hash_skill_names(&known_skills);
        let is_dark = theme.mode == ThemeMode::Dark;
        if self.preview_last_source == raw_text
            && self.preview_last_skills_sig == skills_sig
            && self.preview_last_dark == Some(is_dark)
        {
            return;
        }

        let user_md = format_user_message_markdown(raw_text);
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
        let display = match single_tilde_normalized.as_ref() {
            Some(t) => t.display.clone(),
            None => pre_tilde.to_string(),
        };
        self.preview_single_tilde_escapes
            .sync(single_tilde_normalized.as_ref());

        let text_changed = self.preview_last_source != raw_text;
        let skill_ranges = if known_skills.is_empty() {
            Vec::new()
        } else {
            find_user_message_skill_highlight_ranges(raw_text, &known_skills)
        };
        let skill_bg = theme.inline_skill_token_colors().bg;

        self.preview_text_view.update(cx, |tv, cx| {
            if text_changed {
                tv.set_text(&display, cx);
            }
            if skill_ranges.is_empty() {
                tv.clear_range_highlights(cx);
            } else {
                let rendered = tv.rendered_text();
                let mut highlights = Vec::with_capacity(skill_ranges.len());
                for raw_range in &skill_ranges {
                    if raw_range.start >= raw_range.end {
                        continue;
                    }
                    let base_range = user_md.raw_to_display_range(raw_range.clone());
                    let fn_range = match footnote_normalized.as_ref() {
                        Some(fmd) => fmd.raw_to_display_range(base_range),
                        None => base_range,
                    };
                    let math_range = match math_normalized.as_ref() {
                        Some(mmd) => mmd.raw_to_display_range(fn_range),
                        None => fn_range,
                    };
                    let display_range = match single_tilde_normalized.as_ref() {
                        Some(tmd) => tmd.raw_to_display_range(math_range),
                        None => math_range,
                    };
                    if let Some(rendered_range) = rendered.range_for_source(display_range) {
                        highlights.push(RangeHighlight::new(rendered_range, skill_bg));
                    }
                }
                if highlights.is_empty() {
                    tv.clear_range_highlights(cx);
                } else {
                    let _ = tv.set_range_highlights(highlights, cx);
                }
            }
        });

        self.preview_last_source = raw_text.to_string();
        self.preview_last_skills_sig = skills_sig;
        self.preview_last_dark = Some(is_dark);
    }
}

fn hash_skill_names(names: &BTreeSet<String>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for name in names {
        for b in name.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
pub(crate) fn hash_skill_names_for_test(names: &[&str]) -> u64 {
    let set: BTreeSet<String> = names.iter().map(|s| s.to_ascii_lowercase()).collect();
    hash_skill_names(&set)
}

/// Props passed from `WorkbenchShell::render` to mount the expanded Markdown composer overlay.
pub struct ExpandedComposerRenderProps<'a> {
    pub state: &'a ExpandedComposerState,
    pub viewport_width: f32,
    pub viewport_height: f32,
    pub active_harness: HarnessKind,
    pub selected_model: Option<&'a ModelOption>,
    pub available_models: &'a [ModelOption],
    pub thinking_level: ThinkingLevel,
    pub available_thinking_levels: &'a [ThinkingLevel],
    pub is_remote: bool,
    pub is_composing: bool,
    pub is_submitting: bool,
    pub can_send: bool,
    pub open_menu: Option<ComposerPopupMenu>,
    pub images: &'a [ImageAttachment],
    pub image_thumbnails: &'a BTreeMap<String, Arc<Image>>,
    pub files: &'a [FilePathAttachment],
    pub references: &'a [ThreadReference],
    pub annotations: &'a [DraftAnnotation],
    pub inline_tokens: &'a [DraftInlineToken],
    pub shell: WeakEntity<WorkbenchShell>,
}

fn paper_palette(theme: &GpuiTheme) -> (Hsla, Hsla, Hsla) {
    match theme.mode {
        // Warm Obsidian paper surface (#1c1e22) and header/footer chrome (#181a1e)
        ThemeMode::Dark => (
            Hsla::from(rgb(0x1c1e22)),
            Hsla::from(rgb(0x181a1e)),
            Hsla::from(rgb(0xffffff)).opacity(0.09),
        ),
        // Warm Paper Porcelain surface (#ffffff) and chrome (#faf8f4)
        ThemeMode::Light => (
            Hsla::from(rgb(0xffffff)),
            Hsla::from(rgb(0xfaf8f4)),
            Hsla::from(rgb(0x2d2416)).opacity(0.09),
        ),
    }
}

fn format_toolbar_button(
    theme: &GpuiTheme,
    id: &'static str,
    icon: IconName,
    label: Option<&'static str>,
    tooltip_text: String,
    accent_skill: bool,
    action: impl Fn(&mut WorkbenchShell, &mut Window, &mut Context<WorkbenchShell>) + 'static,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let skill_colors = theme.inline_skill_token_colors();
    let fg = if accent_skill {
        skill_colors.fg
    } else {
        theme.text_muted
    };
    let hover_bg = if accent_skill {
        skill_colors.bg_hover
    } else {
        theme.hover
    };
    let hover_border = if accent_skill {
        skill_colors.border_hover
    } else {
        theme.line
    };
    let hover_fg = if accent_skill {
        skill_colors.fg_hover
    } else {
        theme.text
    };
    div()
        .id(id)
        .h(px(28.))
        .min_w(px(28.))
        .px(px(if label.is_some() { 7. } else { 5. }))
        .rounded(px(6.))
        .border_1()
        .border_color(gpui::transparent_black())
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .hover(move |s| s.bg(hover_bg).border_color(hover_border).text_color(hover_fg))
        .active(|s| s.bg(theme.active))
        .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            // Preserve the active editor selection instead of letting focus move to the button.
            window.prevent_default();
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            action(this, window, cx);
        }))
        .child(
            svg()
                .path(icon.path())
                .size(px(14.))
                .flex_shrink_0()
                .text_color(fg),
        )
        .when_some(label, |btn, text| {
            btn.child(
                div()
                    .text_size(theme.fonts.caption())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(fg)
                    .whitespace_nowrap()
                    .child(text),
            )
        })
}

fn toolbar_sep(theme: &GpuiTheme) -> impl IntoElement {
    div()
        .w(px(1.))
        .h(px(15.))
        .mx(px(3.))
        .flex_shrink_0()
        .bg(theme.line)
}

/// Renders the centered desktop Typora-class expanded composer overlay (`WO-189`).
pub fn render_expanded_composer_overlay(
    theme: &GpuiTheme,
    props: ExpandedComposerRenderProps<'_>,
    window: &mut Window,
    cx: &mut Context<WorkbenchShell>,
) -> impl IntoElement {
    let mode = props.state.mode;
    let (sheet_w, sheet_h) =
        compute_expanded_canvas_size(props.viewport_width, props.viewport_height, mode);
    let (paper_bg, chrome_bg, rim_color) = paper_palette(theme);
    let compact_toolbar = sheet_w < 860.0;

    let raw_text = props.state.textarea.read(cx).value().to_string();
    let stats = compute_draft_stats(&raw_text);
    let stats_label = stats.format_label();

    let queue_state = cx
        .try_global::<ComposerQueuedMessagesState>()
        .cloned()
        .unwrap_or_default();
    let actions = &queue_state.actions;
    let send_enabled =
        props.can_send && !props.is_composing && !props.is_submitting && actions.can_send_or_queue;
    let show_queue_hint = actions.can_stop && send_enabled;

    let handoff_state = cx
        .try_global::<ComposerHandoffState>()
        .cloned()
        .unwrap_or_default();
    let effective_harness = handoff_state
        .staged_target
        .as_ref()
        .map(|s| s.target_harness)
        .unwrap_or(props.active_harness);
    let model_label = handoff_state
        .staged_target
        .as_ref()
        .map(|s| s.model_label.as_str())
        .or_else(|| props.selected_model.map(|m| m.label.as_str()))
        .unwrap_or_else(|| effective_harness.label());
    let active_model_id = handoff_state
        .staged_target
        .as_ref()
        .and_then(|s| s.model_id.as_deref())
        .or_else(|| props.selected_model.map(|m| m.id.as_str()));
    let model_harness_icon =
        crate::sidebar::SidebarHarnessIcon::from_harness_and_model(effective_harness, active_model_id);
    let effective_thinking = handoff_state
        .staged_target
        .as_ref()
        .map(|s| s.thinking_level)
        .unwrap_or(props.thinking_level);
    let thinking_label = format!("思考 · {}", effective_thinking.label());

    let slash_overlay = cx
        .try_global::<slash::SlashMenuOverlayState>()
        .cloned()
        .unwrap_or_default();
    let mention_overlay = cx
        .try_global::<mention::MentionMenuOverlayState>()
        .cloned()
        .unwrap_or_default();
    let confirmed_slash = cx
        .try_global::<slash::ConfirmedSlashCommandState>()
        .and_then(|st| st.active.clone());
    let paste_guard_pending = cx
        .try_global::<ComposerPasteGuardGlobal>()
        .and_then(|g| g.pending.clone());
    let motion_snap = cx
        .try_global::<crate::theme::motion::ShellMotionSnapshot>()
        .cloned()
        .unwrap_or_default();

    let model_open = props.open_menu == Some(ComposerPopupMenu::Model);
    let thinking_open = props.open_menu == Some(ComposerPopupMenu::Thinking);
    let mention_open = mention_overlay.open && props.open_menu.is_none();
    let slash_open = slash_overlay.open && !mention_open && props.open_menu.is_none();

    let (quote_refs, noted_annotations) = partition_quotes_and_noted_annotations(props.annotations);
    let unique_inline_skills: Vec<String> = {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for tok in props.inline_tokens {
            let clean = tok.text.trim().trim_start_matches('/').to_string();
            if !clean.is_empty() && seen.insert(clean.to_ascii_lowercase()) {
                out.push(clean);
            }
        }
        out
    };
    let has_footer_chips = !props.images.is_empty()
        || !props.files.is_empty()
        || !quote_refs.is_empty()
        || !noted_annotations.is_empty()
        || !props.references.is_empty()
        || confirmed_slash.is_some()
        || !unique_inline_skills.is_empty();

    let skill_colors = theme.inline_skill_token_colors();
    let amber = theme.annotation_amber();
    let amber_ink = theme.annotation_amber_ink();
    let amber_soft = theme.annotation_amber_soft();
    let amber_line = theme.annotation_amber_line();

    let preview_width_px = match mode {
        ExpandedEditorMode::Split => ((sheet_w * 0.5) - 48.0).max(240.0),
        ExpandedEditorMode::Preview => (sheet_w - 64.0).min(780.0).max(240.0),
        ExpandedEditorMode::Write => 760.0,
    };

    let build_preview_view = |id: &'static str, max_col_w: Option<f32>| {
        let mut tv = TextView::new(&props.state.preview_text_view)
            .w_full()
            .min_w(px(0.))
            .selectable(true)
            .scrollable(false)
            .style(theme.markdown_text_view_style())
            .inline_code_style(theme.inline_code_text_view_style())
            .on_link_click(crate::thread::transcript_link_handler(
                props.shell.clone(),
                false,
            ));
        if let Some(exts) = crate::thread::transcript_markdown_extensions(
            "expanded-composer-preview",
            &raw_text,
            false,
            preview_width_px,
            props.shell.clone(),
            Some(props.state.preview_single_tilde_escapes.clone()),
        ) {
            tv = tv.markdown_extensions(exts);
        }

        div()
            .id(id)
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&props.state.preview_scroll)
            .px(px(if max_col_w.is_some() { 32. } else { 24. }))
            .py(px(22.))
            .child(
                div()
                    .w_full()
                    .when_some(max_col_w, |col, mw| col.max_w(px(mw)).mx_auto())
                    .min_w(px(0.))
                    .text_size(px(theme.typo.prose_size.max(15.5)))
                    .line_height(px(theme.typo.prose_line_height_dip().max(26.0)))
                    .text_color(theme.text)
                    .when(raw_text.trim().is_empty(), |col| {
                        col.child(
                            div()
                                .py(px(24.))
                                .text_size(px(theme.typo.ui_size))
                                .text_color(theme.text_faint)
                                .child("暂无草稿内容，切换至「写作」或「双栏预览」开始畅写 Markdown…"),
                        )
                    })
                    .when(!raw_text.trim().is_empty(), |col| col.child(tv)),
            )
    };

    let build_editor_pane = |font_px: f32, line_h: f32| {
        let paste_shell = props.shell.clone();
        let click_shell = props.shell.clone();
        let hover_shell = props.shell.clone();
        Textarea::new(&props.state.textarea)
            .h_full()
            .appearance(false)
            .bordered(false)
            .text_size(px(font_px))
            .line_height(px(line_h))
            .text_color(theme.text)
            .bg(gpui::transparent_black())
            .token(|token_ctx, _window, cx| slash::render_inline_skill_token(token_ctx, cx))
            .on_token_click(move |ev, window, cx| {
                let _ = click_shell.update(cx, |this, cx| {
                    this.on_inline_skill_token_click(ev, window, cx);
                });
            })
            .on_token_hover(move |ev, _window, cx| {
                let _ = hover_shell.update(cx, |this, cx| {
                    this.on_inline_skill_token_hover(ev, cx);
                });
            })
            .on_paste(move |clipboard, _window, cx| {
                paste_shell
                    .update(cx, |this, cx| {
                        this.paste_clipboard_item_into_composer(clipboard, cx)
                    })
                    .unwrap_or(false)
            })
    };

    let model_popover_w = COMPOSER_MODEL_POPOVER_WIDTH
        .min((sheet_w - 32.0).max(260.0))
        .min(COMPOSER_MODEL_POPOVER_MAX_WIDTH);
    let model_popover_left = (sheet_w - model_popover_w - 140.0).max(12.0);
    let thinking_popover_w = COMPOSER_THINKING_POPOVER_WIDTH
        .min((sheet_w - 32.0).max(220.0))
        .min(COMPOSER_THINKING_POPOVER_MAX_WIDTH);
    let thinking_popover_left = (sheet_w - thinking_popover_w - 120.0).max(12.0);
    let popover_max_h = (sheet_h * 0.48).clamp(180.0, 320.0);

    div()
        .id("expanded-composer-overlay-root")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        // Independent sibling backdrop handles click-to-collapse while sheet stays occluded
        // without stopping MouseDown propagation so TextView drag selection works cleanly.
        .child(
            div()
                .id("expanded-composer-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(theme.scrim)
                .backdrop_blur(px(8.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.close_expanded_composer(window, cx);
                    }),
                ),
        )
        .child(
            div()
                .id("expanded-composer-sheet")
                .relative()
                .w(px(sheet_w))
                .h(px(sheet_h))
                .rounded(px(18.))
                .bg(paper_bg)
                .border_1()
                .border_color(theme.line_strong)
                .shadow(theme.sh_overlay.clone())
                .occlude()
                .flex()
                .flex_col()
                .can_drop(|value, _, _| {
                    value.is::<DraggedThreadRef>() || value.is::<gpui::ExternalPaths>()
                })
                .on_drop(cx.listener(|this, dragged: &DraggedThreadRef, _, cx| {
                    this.drop_thread_reference_into_composer(dragged.0.clone(), cx);
                }))
                .on_drop(cx.listener(|this, paths: &gpui::ExternalPaths, _, cx| {
                    this.drop_external_paths_into_composer(paths.paths(), cx);
                }))
                // Subtle top specular rim line
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(16.))
                        .right(px(16.))
                        .h(px(1.))
                        .bg(rim_color),
                )
                // ==================== TOP MINIMAL HEADER ====================
                .child(
                    div()
                        .id("expanded-composer-header")
                        .h(px(52.))
                        .px(px(14.))
                        .flex_shrink_0()
                        .rounded_tl(px(18.))
                        .rounded_tr(px(18.))
                        .bg(chrome_bg)
                        .border_b_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        // Left: 3-state segmented mode switcher (Write / Split / Preview)
                        .child(
                            div()
                                .id("expanded-mode-switcher")
                                .flex_shrink_0()
                                .p(px(3.))
                                .rounded(px(9.))
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.line)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(2.))
                                .children(ExpandedEditorMode::ALL.into_iter().map(|tab_mode| {
                                    let active = mode == tab_mode;
                                    let id = match tab_mode {
                                        ExpandedEditorMode::Write => "btn-expanded-mode-write",
                                        ExpandedEditorMode::Split => "btn-expanded-mode-split",
                                        ExpandedEditorMode::Preview => "btn-expanded-mode-preview",
                                    };
                                    div()
                                        .id(id)
                                        .h(px(26.))
                                        .px(px(9.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(if active {
                                            theme.line_strong
                                        } else {
                                            gpui::transparent_black()
                                        })
                                        .bg(if active {
                                            paper_bg
                                        } else {
                                            gpui::transparent_black()
                                        })
                                        .cursor_pointer()
                                        .when(!active, |btn| btn.hover(|s| s.bg(theme.hover)))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.set_expanded_composer_mode(tab_mode, window, cx);
                                        }))
                                        .child(
                                            svg()
                                                .path(tab_mode.icon().path())
                                                .size(px(13.))
                                                .flex_shrink_0()
                                                .text_color(if active {
                                                    theme.brand
                                                } else {
                                                    theme.text_muted
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme.fonts.caption())
                                                .font_weight(if active {
                                                    gpui::FontWeight::SEMIBOLD
                                                } else {
                                                    gpui::FontWeight::MEDIUM
                                                })
                                                .text_color(if active {
                                                    theme.text
                                                } else {
                                                    theme.text_muted
                                                })
                                                .whitespace_nowrap()
                                                .child(tab_mode.label()),
                                        )
                                })),
                        )
                        // Center: restrained floating fine-line Markdown format toolbar
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(mode != ExpandedEditorMode::Preview, |slot| {
                                    slot.child(
                                        div()
                                            .id("expanded-format-toolbar")
                                            .px(px(5.))
                                            .py(px(3.))
                                            .rounded(px(9.))
                                            .bg(paper_bg)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(1.))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-heading",
                                                IconName::Heading,
                                                None,
                                                "标题 H1–H3".to_string(),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::Heading,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-bold",
                                                IconName::Bold,
                                                None,
                                                crate::shortcut_label("加粗 (Ctrl+B)"),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::Bold,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-italic",
                                                IconName::Italic,
                                                None,
                                                crate::shortcut_label("斜体 (Ctrl+I)"),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::Italic,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-inline-code",
                                                IconName::Code,
                                                None,
                                                "行内代码".to_string(),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::InlineCode,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-code-block",
                                                IconName::SquareCode,
                                                (!compact_toolbar).then_some("代码块"),
                                                "代码块".to_string(),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::CodeBlock,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(toolbar_sep(theme))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-list",
                                                IconName::List,
                                                None,
                                                "无序列表".to_string(),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::BulletList,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-quote",
                                                IconName::Quote,
                                                None,
                                                "引用块".to_string(),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::Quote,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-table",
                                                IconName::Table,
                                                None,
                                                "插入表格".to_string(),
                                                false,
                                                |this, window, cx| {
                                                    this.apply_expanded_markdown_format(
                                                        MarkdownFormatAction::Table,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                                cx,
                                            ))
                                            .child(toolbar_sep(theme))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-skill",
                                                IconName::Sparkles,
                                                (!compact_toolbar).then_some("/skill"),
                                                "插入 /skill 玉青胶囊".to_string(),
                                                true,
                                                |this, window, cx| {
                                                    this.toggle_slash_menu_manual(window, cx);
                                                },
                                                cx,
                                            ))
                                            .child(format_toolbar_button(
                                                theme,
                                                "btn-exp-fmt-image",
                                                IconName::Image,
                                                (!compact_toolbar).then_some("图片"),
                                                if props.is_remote {
                                                    "添加图片或文件附件（上传至远端主机）".to_string()
                                                } else {
                                                    "添加图片或文件附件".to_string()
                                                },
                                                false,
                                                |this, window, cx| {
                                                    this.open_expanded_image_picker(window, cx);
                                                },
                                                cx,
                                            )),
                                    )
                                })
                                .when(mode == ExpandedEditorMode::Preview, |slot| {
                                    slot.child(
                                        div()
                                            .text_size(theme.fonts.caption())
                                            .text_color(theme.text_faint)
                                            .child("最终发送排版通读视图"),
                                    )
                                }),
                        )
                        // Right: Minimize2 collapse button
                        .child(
                            div()
                                .id("btn-expanded-collapse")
                                .h(px(30.))
                                .px(px(9.))
                                .flex_shrink_0()
                                .rounded(px(8.))
                                .border_1()
                                .border_color(theme.line)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.hover).border_color(theme.line_strong))
                                .active(|s| s.bg(theme.active))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.))
                                .tooltip(|window, cx| {
                                    Tooltip::new(COMPOSER_COLLAPSE_TOOLTIP).build(window, cx)
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.close_expanded_composer(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path(IconName::Minimize2.path())
                                        .size(px(14.))
                                        .text_color(theme.text_muted),
                                )
                                .child(
                                    div()
                                        .text_size(theme.fonts.caption())
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted)
                                        .child("收起"),
                                ),
                        ),
                )
                // ==================== MAIN WRITING / SPLIT / PREVIEW BODY ====================
                .child(
                    div()
                        .id("expanded-composer-body")
                        .relative()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .when(mode == ExpandedEditorMode::Write, |body| {
                            body.child(
                                div()
                                    .id("expanded-write-canvas")
                                    .flex_1()
                                    .min_h(px(0.))
                                    .h_full()
                                    .px(px(28.))
                                    .py(px(18.))
                                    .flex()
                                    .justify_center()
                                    .child(
                                        div()
                                            .w_full()
                                            .max_w(px(780.))
                                            .h_full()
                                            .min_h(px(0.))
                                            .child(build_editor_pane(15.5, 26.5)),
                                    ),
                            )
                        })
                        .when(mode == ExpandedEditorMode::Split, |body| {
                            body.child(
                                div()
                                    .id("expanded-split-left")
                                    .flex_1()
                                    .min_w(px(0.))
                                    .h_full()
                                    .border_r_1()
                                    .border_color(theme.line)
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .h(px(30.))
                                            .px(px(18.))
                                            .flex_shrink_0()
                                            .bg(chrome_bg)
                                            .border_b_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.meta())
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_faint)
                                                    .child("MARKDOWN 源码"),
                                            )
                                            .child(
                                                div()
                                                    .font(theme.fonts.mono_font.clone())
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(theme.text_faint)
                                                    .child("Enter 换行"),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_h(px(0.))
                                            .w_full()
                                            .px(px(16.))
                                            .py(px(12.))
                                            .child(build_editor_pane(15.0, 25.0)),
                                    ),
                            )
                            .child(
                                div()
                                    .id("expanded-split-right")
                                    .flex_1()
                                    .min_w(px(0.))
                                    .h_full()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .h(px(30.))
                                            .px(px(18.))
                                            .flex_shrink_0()
                                            .bg(chrome_bg)
                                            .border_b_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.meta())
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_faint)
                                                    .child("实时渲染预览"),
                                            )
                                            .child(
                                                div()
                                                    .font(theme.fonts.mono_font.clone())
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(theme.text_faint)
                                                    .child("Pocket4D Markdown"),
                                            ),
                                    )
                                    .child(build_preview_view("expanded-split-preview-scroll", None)),
                            )
                        })
                        .when(mode == ExpandedEditorMode::Preview, |body| {
                            body.child(build_preview_view(
                                "expanded-pure-preview-scroll",
                                Some(780.0),
                            ))
                        }),
                )
                // ==================== UNIFIED FOOTER ====================
                .child(
                    div()
                        .id("expanded-composer-footer")
                        .relative()
                        .flex_shrink_0()
                        .px(px(16.))
                        .py(px(10.))
                        .rounded_bl(px(18.))
                        .rounded_br(px(18.))
                        .bg(chrome_bg)
                        .border_t_1()
                        .border_color(theme.line)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        // Floating popovers anchored directly above the expanded footer
                        .when(mention_open, |foot| {
                            foot.child(mention::render_mention_autocomplete_popover(
                                theme,
                                &mention_overlay,
                                window,
                                cx,
                            ))
                        })
                        .when(slash_open, |foot| {
                            foot.child(slash::render_slash_autocomplete_popover(
                                theme,
                                &slash_overlay,
                                window,
                                cx,
                            ))
                        })
                        .when(model_open, |foot| {
                            foot.child(render_model_popover(
                                theme,
                                (model_popover_left, model_popover_w),
                                popover_max_h,
                                effective_harness,
                                props.available_models,
                                active_model_id,
                                motion_snap.composer_menu_gen,
                                window,
                                cx,
                            ))
                        })
                        .when(thinking_open, |foot| {
                            foot.child(render_thinking_popover(
                                theme,
                                (thinking_popover_left, thinking_popover_w),
                                popover_max_h,
                                effective_thinking,
                                props.available_thinking_levels,
                                motion_snap.composer_menu_gen,
                                window,
                                cx,
                            ))
                        })
                        .when_some(paste_guard_pending, |foot, gs| {
                            foot.child(render_composer_paste_guard_banner(theme, &gs, cx))
                        })
                        // Shared attachment / image / file / annotation / reference / /skill chip strip
                        .when(has_footer_chips, |foot| {
                            foot.child(
                                div()
                                    .id("expanded-composer-chips")
                                    .w_full()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.))
                                    // Image thumbnail chips (click to lightbox, click x to remove)
                                    .children(props.images.iter().enumerate().map(|(idx, att)| {
                                        let thumb = props.image_thumbnails.get(&att.sha256).cloned();
                                        let preview_att = att.clone();
                                        let remove_id = att.id.clone();
                                        let display_name = att.display_name();
                                        div()
                                            .id(SharedString::from(format!("exp-img-chip-{idx}")))
                                            .h(px(28.))
                                            .pl(px(3.))
                                            .pr(px(5.))
                                            .rounded(px(7.))
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line_strong)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-exp-img-preview-{idx}"
                                                    )))
                                                    .w(px(28.))
                                                    .h(px(22.))
                                                    .rounded(px(4.))
                                                    .overflow_hidden()
                                                    .bg(theme.panel)
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            cx.stop_propagation();
                                                            this.preview_draft_image(
                                                                preview_att.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .when_some(thumb, |el, image| {
                                                        el.child(
                                                            gpui::img(image)
                                                                .size_full()
                                                                .object_fit(ObjectFit::Cover),
                                                        )
                                                    })
                                                    .when(
                                                        !props
                                                            .image_thumbnails
                                                            .contains_key(&att.sha256),
                                                        |el| {
                                                            el.child(
                                                                svg()
                                                                    .path(IconName::Image.path())
                                                                    .size(px(12.))
                                                                    .text_color(theme.text_muted),
                                                            )
                                                        },
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .max_w(px(120.))
                                                    .font(theme.fonts.mono_font.clone())
                                                    .text_size(theme.fonts.meta())
                                                    .text_color(theme.text_muted)
                                                    .truncate()
                                                    .child(display_name),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-exp-remove-img-{idx}"
                                                    )))
                                                    .size(px(16.))
                                                    .rounded(px(4.))
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.remove_draft_image(
                                                            remove_id.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::X.path())
                                                            .size(px(10.))
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                    }))
                                    // File attachment chips
                                    .children(props.files.iter().enumerate().map(|(idx, file)| {
                                        let full_path = file.path.clone();
                                        let remove_path = file.path.clone();
                                        let display_name = file.display_name();
                                        let icon_path = if file.is_dir {
                                            IconName::Folder.path()
                                        } else {
                                            IconName::FileText.path()
                                        };
                                        div()
                                            .id(SharedString::from(format!("exp-file-chip-{idx}")))
                                            .h(px(26.))
                                            .pl(px(7.))
                                            .pr(px(4.))
                                            .max_w(px(200.))
                                            .rounded(px(7.))
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .tooltip(move |window, cx| {
                                                Tooltip::new(full_path.clone()).build(window, cx)
                                            })
                                            .child(
                                                svg()
                                                    .path(icon_path)
                                                    .size(px(12.))
                                                    .flex_shrink_0()
                                                    .text_color(theme.text_muted),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .text_size(theme.fonts.caption())
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(display_name),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-exp-remove-file-{idx}"
                                                    )))
                                                    .size(px(16.))
                                                    .rounded(px(4.))
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.remove_draft_file(
                                                            remove_path.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::X.path())
                                                            .size(px(10.))
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                    }))
                                    // Noted annotations chips (amber accent)
                                    .children(noted_annotations.iter().enumerate().map(
                                        |(idx, (num, ann))| {
                                            let remove_id = ann.id.clone();
                                            let note_preview = format!(
                                                "批注 #{} · {}",
                                                num,
                                                ann.compact_quote(22)
                                            );
                                            div()
                                                .id(SharedString::from(format!(
                                                    "exp-anno-chip-{idx}"
                                                )))
                                                .h(px(26.))
                                                .pl(px(7.))
                                                .pr(px(4.))
                                                .max_w(px(230.))
                                                .rounded(px(7.))
                                                .bg(amber_soft)
                                                .border_1()
                                                .border_color(amber_line)
                                                .border_l_2()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .child(
                                                    div()
                                                        .size(px(6.))
                                                        .rounded_full()
                                                        .flex_shrink_0()
                                                        .bg(amber),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .text_size(theme.fonts.caption())
                                                        .text_color(amber_ink)
                                                        .truncate()
                                                        .child(note_preview),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "btn-exp-remove-anno-{idx}"
                                                        )))
                                                        .size(px(16.))
                                                        .rounded(px(4.))
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.remove_draft_annotation(
                                                                    remove_id.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            svg()
                                                                .path(IconName::X.path())
                                                                .size(px(10.))
                                                                .text_color(amber_ink),
                                                        ),
                                                )
                                        },
                                    ))
                                    // Pure quote excerpt chips
                                    .children(quote_refs.iter().enumerate().map(|(idx, ann)| {
                                        let remove_id = ann.id.clone();
                                        let preview = ann.compact_quote(22);
                                        div()
                                            .id(SharedString::from(format!("exp-quote-chip-{idx}")))
                                            .h(px(26.))
                                            .pl(px(7.))
                                            .pr(px(4.))
                                            .max_w(px(220.))
                                            .rounded(px(7.))
                                            .bg(theme.inset)
                                            .border_1()
                                            .border_color(theme.line_strong)
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                svg()
                                                    .path(IconName::ArrowUpRight.path())
                                                    .size(px(12.))
                                                    .flex_shrink_0()
                                                    .text_color(theme.text_muted),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.))
                                                    .text_size(theme.fonts.caption())
                                                    .text_color(theme.text)
                                                    .truncate()
                                                    .child(preview),
                                            )
                                            .child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "btn-exp-remove-quote-{idx}"
                                                    )))
                                                    .size(px(16.))
                                                    .rounded(px(4.))
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.hover))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.remove_draft_annotation(
                                                            remove_id.clone(),
                                                            cx,
                                                        );
                                                    }))
                                                    .child(
                                                        svg()
                                                            .path(IconName::X.path())
                                                            .size(px(10.))
                                                            .text_color(theme.text_faint),
                                                    ),
                                            )
                                    }))
                                    // Thread reference chips
                                    .children(props.references.iter().enumerate().map(
                                        |(idx, reference)| {
                                            let remove_uri = reference.canonical_uri();
                                            let title =
                                                crate::composer::format_reference_chip_title(
                                                    &reference.title,
                                                );
                                            div()
                                                .id(SharedString::from(format!(
                                                    "exp-ref-chip-{idx}"
                                                )))
                                                .h(px(26.))
                                                .pl(px(7.))
                                                .pr(px(4.))
                                                .max_w(px(210.))
                                                .rounded(px(7.))
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.line)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .child(
                                                    svg()
                                                        .path(IconName::Link.path())
                                                        .size(px(12.))
                                                        .flex_shrink_0()
                                                        .text_color(theme.text_muted),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .text_size(theme.fonts.caption())
                                                        .text_color(theme.text)
                                                        .truncate()
                                                        .child(title),
                                                )
                                                .child(
                                                    div()
                                                        .id(SharedString::from(format!(
                                                            "btn-exp-remove-ref-{idx}"
                                                        )))
                                                        .size(px(16.))
                                                        .rounded(px(4.))
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.remove_draft_reference(
                                                                    remove_uri.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            svg()
                                                                .path(IconName::X.path())
                                                                .size(px(10.))
                                                                .text_color(theme.text_faint),
                                                        ),
                                                )
                                        },
                                    ))
                                    // Confirmed slash command chip
                                    .when_some(confirmed_slash.clone(), |row, cmd| {
                                        let display_cmd = cmd.display_command();
                                        row.child(
                                            div()
                                                .id("exp-confirmed-slash-chip")
                                                .h(px(26.))
                                                .pl(px(8.))
                                                .pr(px(4.))
                                                .rounded(px(7.))
                                                .bg(theme.inset)
                                                .border_1()
                                                .border_color(theme.brand.opacity(0.45))
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_size(theme.fonts.caption())
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(theme.brand)
                                                        .child(display_cmd),
                                                )
                                                .child(
                                                    div()
                                                        .id("btn-exp-clear-slash")
                                                        .size(px(16.))
                                                        .rounded(px(4.))
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.hover))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                cx.stop_propagation();
                                                                this.clear_active_confirmed_slash_command(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                        .child(
                                                            svg()
                                                                .path(IconName::X.path())
                                                                .size(px(10.))
                                                                .text_color(theme.text_faint),
                                                        ),
                                                ),
                                        )
                                    })
                                    // Shared inline /skill jade-cyan capsules detected in draft
                                    .children(unique_inline_skills.iter().enumerate().map(
                                        |(idx, name)| {
                                            div()
                                                .id(SharedString::from(format!(
                                                    "exp-inline-skill-pill-{idx}"
                                                )))
                                                .h(px(24.))
                                                .px(px(7.))
                                                .rounded(px(6.))
                                                .bg(skill_colors.bg)
                                                .border_1()
                                                .border_color(skill_colors.border)
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(3.))
                                                .child(
                                                    svg()
                                                        .path(IconName::Zap.path())
                                                        .size(px(11.))
                                                        .text_color(skill_colors.icon),
                                                )
                                                .child(
                                                    div()
                                                        .font(theme.fonts.mono_font.clone())
                                                        .text_size(theme.fonts.meta())
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(skill_colors.fg)
                                                        .child(format!("/{name}")),
                                                )
                                        },
                                    )),
                            )
                        })
                        // Bottom row: real-time stats + hints on left, model/thinking + send on right
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(10.))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(10.))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .id("expanded-composer-stats")
                                                .font(theme.fonts.mono_font.clone())
                                                .font_features(theme.tabular_nums())
                                                .text_size(theme.fonts.caption())
                                                .text_color(theme.text_muted)
                                                .whitespace_nowrap()
                                                .child(stats_label),
                                        )
                                        .when(sheet_w >= 680.0, |row| {
                                            row.child(
                                                div()
                                                    .size(px(3.))
                                                    .rounded_full()
                                                    .flex_shrink_0()
                                                    .bg(theme.text_ghost),
                                            )
                                            .child(
                                                div()
                                                    .text_size(theme.fonts.caption())
                                                    .text_color(theme.text_faint)
                                                    .truncate()
                                                    .child("Enter 自然换行 · 绝不误发"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.))
                                        // Model capsule
                                        .child(
                                            div()
                                                .id("btn-expanded-model")
                                                .h(px(30.))
                                                .max_w(px(210.))
                                                .px(px(9.))
                                                .rounded(px(8.))
                                                .bg(if model_open {
                                                    theme.hover
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if model_open {
                                                    theme.brand
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    s.bg(theme.hover)
                                                        .border_color(theme.line_strong)
                                                })
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(6.))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_composer_menu(
                                                        ComposerPopupMenu::Model,
                                                        cx,
                                                    );
                                                }))
                                                .child(crate::sidebar::render_harness_icon(
                                                    theme,
                                                    model_harness_icon,
                                                    14.0,
                                                ))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w(px(0.))
                                                        .text_size(theme.fonts.caption())
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.text)
                                                        .truncate()
                                                        .child(model_label.to_string()),
                                                ),
                                        )
                                        // Thinking capsule
                                        .child(
                                            div()
                                                .id("btn-expanded-thinking")
                                                .h(px(30.))
                                                .px(px(9.))
                                                .rounded(px(8.))
                                                .bg(if thinking_open {
                                                    theme.hover
                                                } else {
                                                    theme.inset
                                                })
                                                .border_1()
                                                .border_color(if thinking_open {
                                                    theme.brand
                                                } else {
                                                    theme.line
                                                })
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    s.bg(theme.hover)
                                                        .border_color(theme.line_strong)
                                                })
                                                .flex()
                                                .items_center()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.toggle_composer_menu(
                                                        ComposerPopupMenu::Thinking,
                                                        cx,
                                                    );
                                                }))
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.caption())
                                                        .font_weight(gpui::FontWeight::MEDIUM)
                                                        .text_color(theme.text_muted)
                                                        .whitespace_nowrap()
                                                        .child(thinking_label),
                                                ),
                                        )
                                        // Primary Send button (`Ctrl+↵ 发送`)
                                        .child({
                                            let send_label = if props.is_submitting {
                                                "发送中…"
                                            } else if show_queue_hint {
                                                if cfg!(target_os = "macos") {
                                                    "Cmd+↵ 发送"
                                                } else {
                                                    "Ctrl+↵ 发送"
                                                }
                                            } else {
                                                EXPANDED_SEND_SHORTCUT_LABEL
                                            };
                                            let tip = if props.is_submitting {
                                                "正在发送…".to_string()
                                            } else if let Some(ref reason) = actions.blocked_reason {
                                                reason.clone()
                                            } else if actions.primary
                                                == ComposerPrimaryAction::GoPending
                                            {
                                                "当前有待处理交互，请先处理".to_string()
                                            } else {
                                                crate::shortcut_label(
                                                    "发送并收起写稿画布 (Ctrl+Enter)",
                                                )
                                            };
                                            div()
                                                .id("btn-expanded-send")
                                                .h(px(30.))
                                                .px(px(12.))
                                                .rounded(px(8.))
                                                .bg(if send_enabled {
                                                    theme.brand
                                                } else {
                                                    theme.raised
                                                })
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(5.))
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(tip.clone()).build(window, cx)
                                                })
                                                .when(send_enabled, |btn| {
                                                    btn.cursor_pointer()
                                                        .shadow(
                                                            theme.primary_button_metallic_shadow(),
                                                        )
                                                        .hover(|s| s.bg(theme.brand_hover))
                                                        .active(|s| {
                                                            s.bg(theme.brand_press)
                                                                .shadow(Vec::new())
                                                        })
                                                        .on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                cx.stop_propagation();
                                                                this.submit_from_expanded_composer(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                })
                                                .child(
                                                    div()
                                                        .text_size(theme.fonts.caption())
                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                        .text_color(if send_enabled {
                                                            theme.brand_fg
                                                        } else {
                                                            theme.text_ghost
                                                        })
                                                        .whitespace_nowrap()
                                                        .child(send_label),
                                                )
                                                .child(
                                                    svg()
                                                        .path(IconName::ArrowUp.path())
                                                        .size(px(14.))
                                                        .text_color(if send_enabled {
                                                            theme.brand_fg
                                                        } else {
                                                            theme.text_ghost
                                                        }),
                                                )
                                        }),
                                ),
                        ),
                ),
        )
}
