//! Pure, GPUI-free domain models for unified `/` command completion and lightweight
//! 3-field prompt templates (`V3-10`).
//!
//! Design invariants:
//! - Workspace-cached `agy` native commands let blank/unstarted sessions show `/` completions
//!   without spawning `agy.EXE`.
//! - Conflicting or high-token commands (`/swarm`, `/teamwork`,
//!   `/run-workflow`, `/boost`) are folded by default when browsing, yet remain directly
//!   searchable and selectable when the user types matching keywords.
//! - Local `/` prompt templates support ONLY 3 optional frontmatter fields: `harness`, `model`,
//!   and `thinking` (any Roles-style extra field such as `avatar`, `persona`, `role`, `inherits`
//!   is strictly rejected). Selecting a template populates composer text & config once, and
//!   subsequent edits/deletes never mutate already-sent messages or created sessions.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::composer::DraftInlineToken;
use super::mention::fuzzy_match_score;
use super::{HarnessKind, ThinkingLevel};

/// Maximum number of discovered skills retained from filesystem scans (`WO-009`).
pub const DEFAULT_MAX_DISCOVERED_SKILLS: usize = 256;
/// Maximum `SKILL.md` file size read during frontmatter scanning (512 KiB).
const MAX_SKILL_MARKDOWN_BYTES: u64 = 512 * 1024;
/// Maximum display length (in Unicode chars) kept for a parsed skill description.
const MAX_SKILL_DESCRIPTION_CHARS: usize = 240;

/// Canonical command names folded into the default-collapsed high-cost/conflicting section.
pub const DEFAULT_FOLDED_AGY_COMMANDS: &[&str] = &[
    "swarm",
    "teamwork",
    "run-workflow",
    "boost",
];

/// Normalizes a slash command name by trimming whitespace and leading `/` characters.
pub fn normalize_slash_command_name(raw: &str) -> String {
    raw.trim().trim_start_matches('/').trim().to_string()
}

// ACP and skill names can contain punctuation. Only templates have a 64-byte cap.
pub(super) fn has_command_path_separator(name: &str) -> bool {
    name.contains(['/', '\\'])
}

/// Validates a local `/` template command name (non-empty, single token without whitespace or `/`).
pub fn validate_slash_template_name(raw: &str) -> Result<String, String> {
    let normalized = normalize_slash_command_name(raw);
    if normalized.is_empty() {
        return Err("模板命令名不能为空".to_string());
    }
    if normalized.len() > 64 {
        return Err("模板命令名不能超过 64 字节".to_string());
    }
    if has_command_path_separator(&normalized)
        || normalized
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "模板命令名 '{normalized}' 不能包含空白、斜杠或控制字符"
        ));
    }
    Ok(normalized)
}

/// Returns `true` if `name` belongs to the default-folded conflicting/high-token command group
/// (`/swarm`, `/teamwork`, `/run-workflow`, `/boost`).
pub fn is_folded_agy_command(name: &str) -> bool {
    let normalized = normalize_slash_command_name(name).to_ascii_lowercase();
    let hyphenated = normalized.replace('_', "-");
    DEFAULT_FOLDED_AGY_COMMANDS.contains(&hyphenated.as_str())
}

/// One native `/` command or skill advertised by ACP `available_commands_update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgySlashCommand {
    /// Canonical command name without leading `/` (e.g. `"plan"`, `"compact"`, `"swarm"`).
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_hint: Option<String>,
}

impl AgySlashCommand {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_hint: Option<String>,
    ) -> Self {
        Self {
            name: normalize_slash_command_name(&name.into()),
            description: description.into().trim().to_string(),
            input_hint: input_hint
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }

    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }

    pub fn is_folded_by_default(&self) -> bool {
        is_folded_agy_command(&self.name)
    }
}

/// Deduplicates and normalizes a list of ACP slash commands while preserving first-seen order.
pub fn normalize_agy_slash_commands(commands: Vec<AgySlashCommand>) -> Vec<AgySlashCommand> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(commands.len());
    for cmd in commands {
        let name = normalize_slash_command_name(&cmd.name);
        if name.is_empty() {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(AgySlashCommand {
                name,
                description: cmd.description.trim().to_string(),
                input_hint: cmd
                    .input_hint
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            });
        }
    }
    out
}

/// Discovery provenance of an installed `SKILL.md` (`WO-009`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SlashSkillSource {
    /// Workspace-scoped skill (`.agents/skills`, `.codex/skills`, `.gemini/skills`, `.claude/skills`, `.pi/skills`).
    Workspace,
    /// User-level shared agents skill (`~/.agents/skills`).
    UserAgents,
    /// User-level Gemini / Antigravity skill (`~/.gemini/skills`).
    UserGemini,
    /// User-level Codex skill (`~/.codex/skills`).
    UserCodex,
    /// User-level Pi skill (`~/.pi/agent/skills` or `~/.pi/skills`).
    UserPi,
}

impl SlashSkillSource {
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Workspace => "工作区 Skill",
            Self::UserAgents => "全局 Skill",
            Self::UserGemini => "Gemini Skill",
            Self::UserCodex => "Codex Skill",
            Self::UserPi => "Pi Skill",
        }
    }

    /// Stable machine code used in `InlineToken::id` (`skill:<code>:<name>`, `WO-173`).
    pub const fn code(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::UserAgents => "user_agents",
            Self::UserGemini => "user_gemini",
            Self::UserCodex => "user_codex",
            Self::UserPi => "user_pi",
        }
    }

    /// Parses a [`SlashSkillSource`] from its stable machine code (`WO-173`).
    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "workspace" => Some(Self::Workspace),
            "user_agents" => Some(Self::UserAgents),
            "user_gemini" => Some(Self::UserGemini),
            "user_codex" => Some(Self::UserCodex),
            "user_pi" => Some(Self::UserPi),
            _ => None,
        }
    }
}

/// Namespace prefix for in-place composer Skill `InlineToken` IDs (`WO-173`).
pub const INLINE_SKILL_TOKEN_ID_PREFIX: &str = "skill:";

/// Formats a canonical `InlineToken::id` for an installed Skill (`skill:<source_code>:<name>`).
pub fn inline_skill_token_id(source: SlashSkillSource, name: &str) -> String {
    format!(
        "{INLINE_SKILL_TOKEN_ID_PREFIX}{}:{}",
        source.code(),
        normalize_slash_command_name(name)
    )
}

/// Parses an `InlineToken::id` carrying the `skill:` namespace prefix into `(source, skill_name)`.
pub fn parse_inline_skill_token_id(id: &str) -> Option<(Option<SlashSkillSource>, &str)> {
    let rest = id.strip_prefix(INLINE_SKILL_TOKEN_ID_PREFIX)?;
    if let Some((src_code, name)) = rest.split_once(':')
        && let Some(src) = SlashSkillSource::from_code(src_code)
        && !name.is_empty()
    {
        return Some((Some(src), name));
    }
    (!rest.is_empty()).then_some((None, rest))
}

/// Trailing-space decision after replacing a `/query` trigger with an inline Skill token (`WO-173`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrailingSpaceAction {
    /// Reuse existing horizontal whitespace immediately after the token by advancing cursor.
    AdvanceTo(usize),
    /// Insert a single ASCII space `" "` immediately after the token.
    InsertSpace,
}

/// Prevents double spaces when inserting an inline Skill token while keeping a trailing space
/// ready for follow-up arguments (`WO-173`). Newlines are never consumed so cursor stays on line.
pub fn decide_trailing_space_after_inline_token(
    text: &str,
    cursor_after_token: usize,
) -> TrailingSpaceAction {
    if let Some(ch) = text
        .get(cursor_after_token..)
        .and_then(|s| s.chars().next())
        && (ch == ' ' || ch == '\t' || ch == '\u{3000}')
    {
        TrailingSpaceAction::AdvanceTo(cursor_after_token + ch.len_utf8())
    } else {
        TrailingSpaceAction::InsertSpace
    }
}

/// Returns `true` when `trigger` overlaps any existing inline token byte range (`WO-173`),
/// preventing `/` completion from re-opening when the caret moves onto an already confirmed token.
pub fn slash_trigger_overlaps_token_ranges<R>(
    trigger: &SlashTriggerMatch,
    ranges: impl IntoIterator<Item = R>,
) -> bool
where
    R: std::borrow::Borrow<std::ops::Range<usize>>,
{
    ranges.into_iter().any(|item| {
        let r = item.borrow();
        r.start < trigger.end_byte && trigger.start_byte < r.end
    })
}

/// Expands all valid in-place `skill:` inline tokens in `text` into the target harness's native
/// Skill trigger syntax while preserving natural word order and surrounding prose (`WO-173`):
/// - `HarnessKind::Codex` -> `$<name>`
/// - `HarnessKind::Pi` -> `/skill:<name>`
/// - `HarnessKind::Agy` -> `/<name>`
///
/// Out-of-bounds, overlapping, or text-mismatched tokens degrade safely and are ignored.
pub fn expand_inline_skill_tokens_for_harness(
    text: &str,
    tokens: &[DraftInlineToken],
    harness: HarnessKind,
) -> String {
    if tokens.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let mut valid: Vec<&DraftInlineToken> = tokens
        .iter()
        .filter(|t| {
            t.id.starts_with(INLINE_SKILL_TOKEN_ID_PREFIX)
                && t.start < t.end
                && t.end <= text.len()
                && text.is_char_boundary(t.start)
                && text.is_char_boundary(t.end)
                && &text[t.start..t.end] == t.text.as_str()
        })
        .collect();
    if valid.is_empty() {
        return text.to_string();
    }
    valid.sort_by_key(|t| (t.start, t.end));

    let mut out = String::with_capacity(text.len() + valid.len() * 7);
    let mut cursor = 0usize;
    for tok in valid {
        if tok.start < cursor {
            continue;
        }
        let name = normalize_slash_command_name(&tok.text);
        if name.is_empty() {
            continue;
        }
        out.push_str(&text[cursor..tok.start]);
        match harness {
            HarnessKind::Codex => {
                out.push('$');
                out.push_str(&name);
            }
            HarnessKind::Pi => {
                out.push_str("/skill:");
                out.push_str(&name);
            }
            HarnessKind::Agy
            | HarnessKind::OpenCode
            | HarnessKind::QwenCode
            | HarnessKind::Kilo
            | HarnessKind::Omp
            | HarnessKind::Cline => {
                out.push('/');
                out.push_str(&name);
            }
        }
        cursor = tok.end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn is_skill_word_terminator(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '/' | '\\'
                | '`'
                | '\''
                | '"'
                | ','
                | ';'
                | '!'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '<'
                | '>'
                | '$'
                | '，'
                | '。'
                | '！'
                | '？'
                | '；'
                | '：'
                | '、'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn is_trailing_sentence_punct(ch: char) -> bool {
    matches!(ch, '.' | ':' | ',' | ';' | '!' | '?')
}

fn is_valid_codex_skill_name(name: &str, known_lower: &BTreeSet<String>) -> bool {
    if !is_valid_skill_name(name) {
        return false;
    }
    let Some(first) = name.chars().next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if known_lower.contains(&lower) {
        return true;
    }
    // Exclude ALL_CAPS environment variables (`$PATH`, `$HOME`, `$P4D_CLI_PATH`) unless installed.
    name.chars().any(|c| c.is_ascii_lowercase())
}

fn scan_plain_segment_for_skills(
    raw: &str,
    seg_start: usize,
    seg_end: usize,
    known_lower: &BTreeSet<String>,
    out: &mut Vec<std::ops::Range<usize>>,
) {
    let segment = &raw[seg_start..seg_end];
    let bytes = segment.as_bytes();
    let mut i = 0usize;
    let mut prev_is_boundary = seg_start == 0
        || raw[..seg_start]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);

    while i < segment.len() {
        let ch = segment[i..].chars().next().expect("valid char boundary");
        let ch_len = ch.len_utf8();

        if ch == '`' {
            // Inline code span: count opening backticks and skip to matching closing run if present.
            let mut ticks = 0usize;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let after_open = i + ticks;
            let mut scan = after_open;
            let mut closed_at = None;
            while scan < bytes.len() {
                if bytes[scan] == b'`' {
                    let mut run = 0usize;
                    while scan + run < bytes.len() && bytes[scan + run] == b'`' {
                        run += 1;
                    }
                    if run == ticks {
                        closed_at = Some(scan + run);
                        break;
                    }
                    scan += run;
                } else {
                    scan += 1;
                }
            }
            if let Some(end_ix) = closed_at {
                i = end_ix;
            } else {
                i = after_open;
            }
            prev_is_boundary = false;
            continue;
        }

        if prev_is_boundary && (ch == '/' || ch == '$') {
            if ch == '/' && segment[i..].starts_with("/skill:") {
                let name_start = i + "/skill:".len();
                let mut end = name_start;
                while end < segment.len() {
                    let c = segment[end..].chars().next().expect("valid char");
                    if is_skill_word_terminator(c) {
                        break;
                    }
                    end += c.len_utf8();
                }
                let next_char = segment[end..].chars().next();
                let is_path_continuation = matches!(next_char, Some('/' | '\\'));
                let mut trimmed_end = end;
                while trimmed_end > name_start {
                    let last = segment[name_start..trimmed_end]
                        .chars()
                        .next_back()
                        .expect("non-empty");
                    if is_trailing_sentence_punct(last) {
                        trimmed_end -= last.len_utf8();
                    } else {
                        break;
                    }
                }
                let name = &segment[name_start..trimmed_end];
                if !is_path_continuation && is_valid_skill_name(name) {
                    out.push((seg_start + i)..(seg_start + trimmed_end));
                    i = trimmed_end;
                    prev_is_boundary = false;
                    continue;
                }
            } else if ch == '/' && !segment[i..].starts_with("//") {
                let name_start = i + 1;
                let mut end = name_start;
                while end < segment.len() {
                    let c = segment[end..].chars().next().expect("valid char");
                    if is_skill_word_terminator(c) {
                        break;
                    }
                    end += c.len_utf8();
                }
                let next_char = segment[end..].chars().next();
                let is_path_continuation = matches!(next_char, Some('/' | '\\'));
                let mut trimmed_end = end;
                while trimmed_end > name_start {
                    let last = segment[name_start..trimmed_end]
                        .chars()
                        .next_back()
                        .expect("non-empty");
                    if is_trailing_sentence_punct(last) {
                        trimmed_end -= last.len_utf8();
                    } else {
                        break;
                    }
                }
                let name = &segment[name_start..trimmed_end];
                if !is_path_continuation
                    && is_valid_skill_name(name)
                    && known_lower.contains(&name.to_ascii_lowercase())
                {
                    out.push((seg_start + i)..(seg_start + trimmed_end));
                    i = trimmed_end;
                    prev_is_boundary = false;
                    continue;
                }
            } else if ch == '$' && !segment[i..].starts_with("$$") {
                let name_start = i + 1;
                let mut end = name_start;
                while end < segment.len() {
                    let c = segment[end..].chars().next().expect("valid char");
                    if is_skill_word_terminator(c) {
                        break;
                    }
                    end += c.len_utf8();
                }
                let next_char = segment[end..].chars().next();
                let is_inline_math = next_char == Some('$');
                let mut trimmed_end = end;
                while trimmed_end > name_start {
                    let last = segment[name_start..trimmed_end]
                        .chars()
                        .next_back()
                        .expect("non-empty");
                    if is_trailing_sentence_punct(last) {
                        trimmed_end -= last.len_utf8();
                    } else {
                        break;
                    }
                }
                let name = &segment[name_start..trimmed_end];
                if !is_inline_math && is_valid_codex_skill_name(name, known_lower) {
                    out.push((seg_start + i)..(seg_start + trimmed_end));
                    i = trimmed_end;
                    prev_is_boundary = false;
                    continue;
                }
            }
        }

        prev_is_boundary = ch.is_whitespace();
        i += ch_len;
    }
}

/// Scans a sent user message for in-place Skill invocation tokens outside fenced code blocks and
/// inline code spans so Wish Slip bubbles can render subtle jade-cyan inline highlights (`WO-173`):
/// - `/skill:<name>` (Pi native trigger)
/// - `$<name>` (Codex native trigger, excluding numbers/math/ALL_CAPS env vars)
/// - `/<name>` matching `known_skill_names` (Agy native trigger, excluding filesystem paths)
pub fn find_user_message_skill_highlight_ranges(
    raw: &str,
    known_skill_names: &BTreeSet<String>,
) -> Vec<std::ops::Range<usize>> {
    if raw.is_empty() {
        return Vec::new();
    }
    let known_lower: BTreeSet<String> = known_skill_names
        .iter()
        .map(|s| normalize_slash_command_name(s).to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut out = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut plain_start: Option<usize> = None;
    let mut offset = 0usize;

    for line in raw.split_inclusive('\n') {
        let line_no_nl = line.trim_end_matches(['\r', '\n']);
        let leading_spaces = line_no_nl.bytes().take_while(|&b| b == b' ').count();
        let trimmed = if leading_spaces <= 3 {
            &line_no_nl[leading_spaces..]
        } else {
            line_no_nl
        };

        if let Some((fence_byte, fence_len)) = fence {
            let run = trimmed.bytes().take_while(|&b| b == fence_byte).count();
            if leading_spaces <= 3
                && run >= fence_len
                && trimmed[run..].bytes().all(|b| b == b' ' || b == b'\t')
            {
                fence = None;
            }
        } else if leading_spaces <= 3
            && (trimmed.starts_with("```") || trimmed.starts_with("~~~"))
        {
            if let Some(start) = plain_start.take() {
                scan_plain_segment_for_skills(raw, start, offset, &known_lower, &mut out);
            }
            let fence_byte = trimmed.as_bytes()[0];
            let fence_len = trimmed.bytes().take_while(|&b| b == fence_byte).count();
            fence = Some((fence_byte, fence_len));
        } else if plain_start.is_none() {
            plain_start = Some(offset);
        }

        offset += line.len();
    }

    if let Some(start) = plain_start {
        scan_plain_segment_for_skills(raw, start, raw.len(), &known_lower, &mut out);
    }
    out
}

/// One installed `SKILL.md` discovered from workspace or user skill directories (`WO-009`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashSkillEntry {
    /// Canonical skill command name without leading `/` (e.g. `"workorder"`, `"systematic-debugging"`).
    pub name: String,
    /// Concise single-line description parsed from `SKILL.md` frontmatter.
    #[serde(default)]
    pub description: String,
    /// Discovery provenance (workspace overrides user-level on duplicate names).
    pub source: SlashSkillSource,
    /// Optional path to the backing `SKILL.md` file on disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_md_path: Option<String>,
}

impl SlashSkillEntry {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        source: SlashSkillSource,
        skill_md_path: Option<String>,
    ) -> Self {
        Self {
            name: normalize_slash_command_name(&name.into()),
            description: compact_skill_description(&description.into()),
            source,
            skill_md_path: skill_md_path
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty()),
        }
    }

    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }
}

/// One protocol or built-in `/` command available for a specific harness (`WO-009`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessSlashCommand {
    pub harness: HarnessKind,
    /// Canonical command name without leading `/` (e.g. `"plan"`, `"compact"`, `"review"`).
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
}

impl HarnessSlashCommand {
    pub fn new(
        harness: HarnessKind,
        name: impl Into<String>,
        description: impl Into<String>,
        input_hint: Option<String>,
    ) -> Self {
        Self {
            harness,
            name: normalize_slash_command_name(&name.into()),
            description: description.into().trim().to_string(),
            input_hint: input_hint
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        }
    }

    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }
}

/// Returns protocol-verified built-in slash commands guaranteed to execute over `harness`'s
/// current transport without spawning any child process (`WO-009`).
///
/// Transport honesty invariant:
/// - `Pi` RPC `prompt` only expands `/skill:<name>` (covered by the Skills section) and prompt
///   templates; TUI commands such as `/compact`, `/tree`, `/fork`, `/reload`, `/new` are NOT
///   executed by RPC `prompt` and are therefore omitted until wired to dedicated RPC methods.
/// - `Codex` `turn/start` sends plain text inputs; TUI commands such as `/compact`, `/review`,
///   `/diff`, `/status`, `/init`, `/plan` are NOT executed by `turn/start` and are omitted.
/// - `Agy` exposes real commands via ACP `available_commands_update` (live session or SQLite
///   workspace cache) rather than hardcoded guesses.
pub fn builtin_slash_commands_for_harness(harness: HarnessKind) -> Vec<HarnessSlashCommand> {
    match harness {
        HarnessKind::Codex
        | HarnessKind::Pi
        | HarnessKind::Agy
        | HarnessKind::OpenCode
        | HarnessKind::QwenCode
        | HarnessKind::Kilo
        | HarnessKind::Omp
        | HarnessKind::Cline => Vec::new(),
    }
}

/// Formats the prompt submission text for invoking an installed skill on `harness` (`WO-009`).
///
/// - `Codex`: `$<name>` (native Codex skill trigger)
/// - `Pi`: `/skill:<name>` (native Pi RPC skill trigger)
/// - `Agy`: `/<name>` (native ACP slash command / skill trigger)
pub fn format_skill_invocation_text(
    harness: HarnessKind,
    skill_name: &str,
    body_text: &str,
) -> String {
    let name = normalize_slash_command_name(skill_name);
    let trigger = match harness {
        HarnessKind::Codex => format!("${name}"),
        HarnessKind::Pi => format!("/skill:{name}"),
        HarnessKind::Agy
        | HarnessKind::OpenCode
        | HarnessKind::QwenCode
        | HarnessKind::Kilo
        | HarnessKind::Omp
        | HarnessKind::Cline => format!("/{name}"),
    };
    let trimmed = body_text.trim_start();
    if trimmed.trim().is_empty() {
        trigger
    } else {
        format!("{trigger} {trimmed}")
    }
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '\\' || c.is_control())
}

fn compact_skill_description(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let short: String = chars.by_ref().take(MAX_SKILL_DESCRIPTION_CHARS).collect();
    if chars.next().is_some() {
        format!("{short}…")
    } else {
        short
    }
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parses a `SKILL.md` file's frontmatter (`name` and `description`) with support for single-line,
/// quoted, and YAML block scalars (`>`, `>-`, `|`, `|-`, etc.), falling back cleanly to
/// `fallback_name` when `name:` is omitted (`WO-009`).
pub fn parse_skill_markdown(
    fallback_name: &str,
    raw_markdown: &str,
    source: SlashSkillSource,
    skill_md_path: Option<String>,
) -> Option<SlashSkillEntry> {
    let normalized = raw_markdown.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{feff}');

    let mut parsed_name: Option<String> = None;
    let mut parsed_description: Option<String> = None;
    let mut body_after_frontmatter: Option<&str> = None;

    if let Some(after_open) = trimmed.strip_prefix("---\n") {
        let mut closing_span = None;
        let mut offset = 0usize;
        for line in after_open.split_inclusive('\n') {
            if line.trim_end_matches('\n').trim() == "---" {
                closing_span = Some((offset, offset + line.len()));
                break;
            }
            offset += line.len();
        }
        if let Some((header_end, body_start)) = closing_span {
            body_after_frontmatter = Some(&after_open[body_start..]);
            let header_lines: Vec<&str> = after_open[..header_end].lines().collect();
            let mut idx = 0usize;
            while idx < header_lines.len() {
                let raw_line = header_lines[idx];
                let line_trimmed = raw_line.trim();
                if line_trimmed.is_empty()
                    || line_trimmed.starts_with('#')
                    || raw_line.starts_with(' ')
                    || raw_line.starts_with('\t')
                {
                    idx += 1;
                    continue;
                }
                let Some((raw_key, raw_val)) = raw_line.split_once(':') else {
                    idx += 1;
                    continue;
                };
                let key = raw_key.trim().to_ascii_lowercase();
                let val_trimmed = raw_val.trim();
                match key.as_str() {
                    "name" => {
                        let candidate = normalize_slash_command_name(&unquote_yaml_scalar(val_trimmed));
                        if !candidate.is_empty() {
                            parsed_name = Some(candidate);
                        }
                        idx += 1;
                    }
                    "description" => {
                        let is_block_scalar = matches!(
                            val_trimmed,
                            ">" | ">-" | ">+" | "|" | "|-" | "|+"
                        );
                        let mut parts: Vec<String> = Vec::new();
                        if !is_block_scalar && !val_trimmed.is_empty() {
                            parts.push(unquote_yaml_scalar(val_trimmed));
                        }
                        idx += 1;
                        while idx < header_lines.len() {
                            let cont = header_lines[idx];
                            if cont.starts_with(' ') || cont.starts_with('\t') {
                                let piece = cont.trim();
                                if !piece.is_empty() {
                                    parts.push(piece.to_string());
                                }
                                idx += 1;
                            } else if cont.trim().is_empty() && is_block_scalar {
                                idx += 1;
                            } else {
                                break;
                            }
                        }
                        let joined = compact_skill_description(&parts.join(" "));
                        if !joined.is_empty() {
                            parsed_description = Some(joined);
                        }
                    }
                    _ => {
                        idx += 1;
                    }
                }
            }
        }
    }

    let name = parsed_name.unwrap_or_else(|| normalize_slash_command_name(fallback_name));
    if !is_valid_skill_name(&name) {
        return None;
    }

    let description = parsed_description.unwrap_or_else(|| {
        // Graceful fallback when frontmatter omits `description:`: take first meaningful heading/line
        // strictly from the body following any closed frontmatter block.
        let body = body_after_frontmatter.unwrap_or(trimmed);
        body.lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && *line != "---")
            .map(|line| compact_skill_description(line.trim_start_matches('#').trim()))
            .unwrap_or_default()
    });

    Some(SlashSkillEntry::new(name, description, source, skill_md_path))
}

/// Deduplicates and normalizes a list of discovered skills, preserving highest-priority provenance
/// (`Workspace` before user-level directories) and sorting deterministically (`WO-009`).
pub fn normalize_slash_skills(skills: Vec<SlashSkillEntry>) -> Vec<SlashSkillEntry> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(skills.len());
    for skill in skills {
        let name = normalize_slash_command_name(&skill.name);
        if !is_valid_skill_name(&name) {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(SlashSkillEntry {
                name,
                description: compact_skill_description(&skill.description),
                source: skill.source,
                skill_md_path: skill
                    .skill_md_path
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty()),
            });
        }
    }
    out.sort_by(|a, b| {
        let a_ws = a.source != SlashSkillSource::Workspace;
        let b_ws = b.source != SlashSkillSource::Workspace;
        a_ws.cmp(&b_ws)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    out
}

/// Resolves the current OS user's home directory from standard environment variables (`USERPROFILE`
/// on Windows, `HOME` on Unix/MSYS) without spawning any process (`WO-009`).
pub fn resolve_user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Returns the prioritized list of workspace-level and user-level skill roots scanned for `SKILL.md`
/// (`WO-009`). Earlier roots take precedence on duplicate skill names.
pub fn default_skill_scan_roots(
    workspace_root: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<(PathBuf, SlashSkillSource)> {
    let mut roots = Vec::new();
    if let Some(ws) = workspace_root
        && !ws.as_os_str().is_empty()
    {
        for rel in [
            ".agents/skills",
            ".codex/skills",
            ".gemini/skills",
            ".claude/skills",
            ".pi/skills",
        ] {
            roots.push((ws.join(rel), SlashSkillSource::Workspace));
        }
    }
    if let Some(home) = home_dir
        && !home.as_os_str().is_empty()
    {
        roots.push((home.join(".agents").join("skills"), SlashSkillSource::UserAgents));
        roots.push((home.join(".gemini").join("skills"), SlashSkillSource::UserGemini));
        roots.push((home.join(".codex").join("skills"), SlashSkillSource::UserCodex));
        roots.push((
            home.join(".pi").join("agent").join("skills"),
            SlashSkillSource::UserPi,
        ));
        roots.push((home.join(".pi").join("skills"), SlashSkillSource::UserPi));
    }
    roots
}

fn find_skill_markdown_in_dir(dir: &Path) -> Option<PathBuf> {
    let upper = dir.join("SKILL.md");
    if upper.is_file() {
        return Some(upper);
    }
    let lower = dir.join("skill.md");
    if lower.is_file() {
        return Some(lower);
    }
    None
}

/// Scans `roots` in priority order for `<root>/<skill-dir>/SKILL.md` files, parsing frontmatter and
/// deduplicating by case-insensitive skill name (`WO-009`).
///
/// Missing or unreadable directories degrade safely without panicking or failing.
pub fn scan_skills_in_roots(roots: &[(PathBuf, SlashSkillSource)]) -> Vec<SlashSkillEntry> {
    let mut seen = BTreeSet::new();
    let mut discovered = Vec::new();

    for (root_dir, source) in roots {
        if discovered.len() >= DEFAULT_MAX_DISCOVERED_SKILLS {
            break;
        }
        let Ok(entries) = std::fs::read_dir(root_dir) else {
            continue;
        };
        let mut child_dirs: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                let dir_name = entry.file_name().to_string_lossy().trim().to_string();
                if dir_name.is_empty() || dir_name.starts_with('.') {
                    return None;
                }
                Some((dir_name, path))
            })
            .collect();
        child_dirs.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));

        for (dir_name, skill_dir) in child_dirs {
            if discovered.len() >= DEFAULT_MAX_DISCOVERED_SKILLS {
                break;
            }
            let Some(skill_md) = find_skill_markdown_in_dir(&skill_dir) else {
                continue;
            };
            if let Ok(meta) = std::fs::metadata(&skill_md)
                && meta.len() > MAX_SKILL_MARKDOWN_BYTES
            {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&skill_md) else {
                continue;
            };
            let path_str = skill_md.to_string_lossy().into_owned();
            if let Some(entry) = parse_skill_markdown(&dir_name, &raw, *source, Some(path_str)) {
                let key = entry.name.to_ascii_lowercase();
                if seen.insert(key) {
                    discovered.push(entry);
                }
            }
        }
    }

    normalize_slash_skills(discovered)
}

/// Scans standard workspace-level and user-level skill directories (`~/.agents/skills`,
/// `~/.gemini/skills`, `~/.codex/skills`, `~/.pi/agent/skills`, and `<workspace>/.agents/skills`,
/// `.codex/skills`, `.gemini/skills`, `.claude/skills`, `.pi/skills`) (`WO-009`).
pub fn scan_installed_skills(workspace_root: Option<&Path>) -> Vec<SlashSkillEntry> {
    let home = resolve_user_home_dir();
    let roots = default_skill_scan_roots(workspace_root, home.as_deref());
    scan_skills_in_roots(&roots)
}

/// Lightweight user-authored local `/` prompt template (`V3-10`).
///
/// Strictly limited to 3 optional config header fields (`harness`, `model`, `thinking`) —
/// `#[serde(deny_unknown_fields)]` prevents any Roles-style metadata contamination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlashPromptTemplate {
    /// Slash command name without leading `/` (e.g. `"review"`).
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Prompt body inserted into the composer when selected.
    pub body: String,
    /// Optional 1/3 header field: target Harness (`codex` / `pi` / `agy`).
    #[serde(default)]
    pub harness: Option<HarnessKind>,
    /// Optional 2/3 header field: target model ID.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional 3/3 header field: target thinking effort level.
    #[serde(default)]
    pub thinking: Option<ThinkingLevel>,
}

impl SlashPromptTemplate {
    pub fn display_command(&self) -> String {
        format!("/{}", self.name)
    }

    /// Formats a compact badge summary of the optional 3-field header (e.g. `"agy · gemini-2.5-pro · 高"`).
    pub fn config_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(h) = self.harness {
            parts.push(h.label().to_string());
        }
        if let Some(ref m) = self.model
            && !m.trim().is_empty()
        {
            parts.push(m.trim().to_string());
        }
        if let Some(t) = self.thinking {
            parts.push(t.label().to_string());
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Validates and canonicalizes this template's name, body, and optional 3-field header.
    pub fn validated(self) -> Result<Self, String> {
        let name = validate_slash_template_name(&self.name)?;
        let body = self.body.trim().to_string();
        if body.is_empty() {
            return Err("模板提示词正文不能为空".to_string());
        }
        let model = self
            .model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        Ok(Self {
            name,
            description: self.description.trim().to_string(),
            body,
            harness: self.harness,
            model,
            thinking: self.thinking,
        })
    }
}

/// Parses a local `/` prompt template from Markdown with an optional strict 3-field YAML-style
/// frontmatter block (`harness`, `model`, `thinking` ONLY).
///
/// Rejects any unknown/role-like frontmatter keys (`avatar`, `persona`, `role`, `inherits`, etc.).
pub fn parse_slash_template_markdown(
    name: &str,
    description: &str,
    raw_markdown: &str,
) -> Result<SlashPromptTemplate, String> {
    let name = validate_slash_template_name(name)?;
    let normalized_newlines = raw_markdown.replace("\r\n", "\n");
    let trimmed_start = normalized_newlines.trim_start_matches('\u{feff}');

    let mut harness: Option<HarnessKind> = None;
    let mut model: Option<String> = None;
    let mut thinking: Option<ThinkingLevel> = None;
    let mut seen_harness = false;
    let mut seen_model = false;
    let mut seen_thinking = false;

    let body = if let Some(after_open) = trimmed_start.strip_prefix("---\n") {
        let mut closing_offset = None;
        let mut offset = 0usize;
        for line in after_open.split_inclusive('\n') {
            let line_no_nl = line.trim_end_matches('\n').trim();
            if line_no_nl == "---" {
                closing_offset = Some((offset, offset + line.len()));
                break;
            }
            offset += line.len();
        }
        let Some((header_end, body_start)) = closing_offset else {
            return Err("模板头缺少闭合分隔符 `---`".to_string());
        };
        let header_block = &after_open[..header_end];
        for (line_idx, raw_line) in header_block.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((raw_key, raw_val)) = line.split_once(':') else {
                return Err(format!(
                    "模板头第 {} 行格式无效（应为 `key: value`）：{line}",
                    line_idx + 1
                ));
            };
            let key = raw_key.trim().to_ascii_lowercase();
            let val = raw_val
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim();
            match key.as_str() {
                "harness" => {
                    if seen_harness {
                        return Err("模板头重复声明字段 'harness'".to_string());
                    }
                    seen_harness = true;
                    if !val.is_empty() {
                        harness = Some(HarnessKind::from_code(val).ok_or_else(|| {
                            format!(
                                "模板头 harness 值 '{val}' 无效（仅支持 codex / pi / agy）"
                            )
                        })?);
                    }
                }
                "model" => {
                    if seen_model {
                        return Err("模板头重复声明字段 'model'".to_string());
                    }
                    seen_model = true;
                    if !val.is_empty() {
                        model = Some(val.to_string());
                    }
                }
                "thinking" => {
                    if seen_thinking {
                        return Err("模板头重复声明字段 'thinking'".to_string());
                    }
                    seen_thinking = true;
                    if !val.is_empty() {
                        thinking = Some(ThinkingLevel::from_code(val).ok_or_else(|| {
                            format!(
                                "模板头 thinking 值 '{val}' 无效（仅支持 off / minimal / low / medium / high / xhigh / max / ultra）"
                            )
                        })?);
                    }
                }
                other => {
                    return Err(format!(
                        "模板头仅支持可选 3 字段 harness / model / thinking，禁止字段 '{other}'"
                    ));
                }
            }
        }
        after_open[body_start..].trim().to_string()
    } else {
        trimmed_start.trim().to_string()
    };

    SlashPromptTemplate {
        name,
        description: description.trim().to_string(),
        body,
        harness,
        model,
        thinking,
    }
    .validated()
}

/// Validates a raw JSON value as a strict [`SlashPromptTemplate`], rejecting any Roles-style
/// extra fields (`avatar`, `persona`, `inherits`, `role`, etc.).
pub fn parse_slash_template_json(raw: &Value) -> Result<SlashPromptTemplate, String> {
    let tpl: SlashPromptTemplate = serde_json::from_value(raw.clone())
        .map_err(|err| format!("模板 JSON 包含非法或不支持的字段：{err}"))?;
    tpl.validated()
}

/// Formats a [`SlashPromptTemplate`] as Markdown with optional 3-field frontmatter.
pub fn format_slash_template_markdown(tpl: &SlashPromptTemplate) -> String {
    let mut header = Vec::new();
    if let Some(h) = tpl.harness {
        header.push(format!("harness: {}", h.code()));
    }
    if let Some(ref m) = tpl.model
        && !m.trim().is_empty()
    {
        header.push(format!("model: {}", m.trim()));
    }
    if let Some(t) = tpl.thinking {
        header.push(format!("thinking: {}", t.code()));
    }
    if header.is_empty() {
        tpl.body.clone()
    } else {
        format!("---\n{}\n---\n\n{}", header.join("\n"), tpl.body)
    }
}

/// Source of the currently projected `agy` native command list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgyCommandsSource {
    /// Live commands emitted by the currently running `agy` ACP session.
    LiveSession,
    /// Workspace-level cached commands from SQLite `app_preferences` (zero process spawn).
    WorkspaceCache,
    /// Neither live nor cached commands exist yet for this workspace.
    #[default]
    Empty,
}

impl AgyCommandsSource {
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::LiveSession => "实时会话",
            Self::WorkspaceCache => "工作区缓存",
            Self::Empty => "暂无缓存",
        }
    }
}

/// Active `/` trigger span detected in composer text at the current cursor byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashTriggerMatch {
    /// Byte offset of the triggering `/` character in composer text.
    pub start_byte: usize,
    /// Byte offset of the end of the slash token (usually cursor offset).
    pub end_byte: usize,
    /// Query text immediately following `/` (without leading `/`).
    pub query: String,
}

/// Detects a line-start or word-start `/` completion trigger immediately before `cursor_byte`.
///
/// Examples:
/// - `"/pl"` (cursor=3) -> `Some(SlashTriggerMatch { start_byte: 0, end_byte: 3, query: "pl" })`
/// - `"先执行 /sw"` (cursor=len) -> `Some(..., query: "sw")`
/// - `"https://example.com/a"` -> `None` (`/` is not at line-start or word-start)
pub fn detect_slash_trigger(text: &str, cursor_byte: usize) -> Option<SlashTriggerMatch> {
    let end = cursor_byte.min(text.len());
    if !text.is_char_boundary(end) {
        return None;
    }
    let before = &text[..end];
    let token_start = before
        .char_indices()
        .rev()
        .find_map(|(idx, ch)| ch.is_whitespace().then_some(idx + ch.len_utf8()))
        .unwrap_or(0);
    let token = &before[token_start..];
    let query = token.strip_prefix('/')?;
    // Ignore double-slash paths or URL-like patterns such as `//comment`.
    if query.starts_with('/') {
        return None;
    }
    Some(SlashTriggerMatch {
        start_byte: token_start,
        end_byte: end,
        query: query.to_string(),
    })
}

/// Replaces `trigger` inside `text` with `replacement` and returns `(new_text, new_cursor_byte)`.
pub fn replace_slash_trigger(
    text: &str,
    trigger: &SlashTriggerMatch,
    replacement: &str,
) -> (String, usize) {
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.min(text.len()).max(start);
    let mut out = String::with_capacity(text.len() - (end - start) + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(replacement);
    let new_cursor = out.len();
    out.push_str(&text[end..]);
    (out, new_cursor)
}

/// Selectable item inside the unified `/` completion menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashMenuItem {
    LocalTemplate(SlashPromptTemplate),
    Skill(SlashSkillEntry),
    HarnessCommand(HarnessSlashCommand),
    AgyCommand {
        command: AgySlashCommand,
        folded: bool,
    },
}

impl SlashMenuItem {
    pub fn command_name(&self) -> &str {
        match self {
            Self::LocalTemplate(tpl) => &tpl.name,
            Self::Skill(skill) => &skill.name,
            Self::HarnessCommand(cmd) => &cmd.name,
            Self::AgyCommand { command, .. } => &command.name,
        }
    }

    pub fn is_folded(&self) -> bool {
        matches!(self, Self::AgyCommand { folded: true, .. })
    }
}

/// Filtered, grouped projection of the unified `/` menu ready for rendering and keyboard navigation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlashMenuProjection {
    pub query: String,
    pub active_harness: Option<HarnessKind>,
    pub agy_source: AgyCommandsSource,
    pub local_templates: Vec<SlashPromptTemplate>,
    pub skills: Vec<SlashSkillEntry>,
    pub harness_commands: Vec<HarnessSlashCommand>,
    pub agy_commands: Vec<AgySlashCommand>,
    pub folded_commands: Vec<AgySlashCommand>,
    /// True when folded commands are currently visible (either manually expanded or matched by search).
    pub folded_visible: bool,
    /// True while background skill discovery is still scanning workspace/user directories.
    pub is_scanning_skills: bool,
}

impl SlashMenuProjection {
    /// Builds the grouped `/` menu projection from local templates and `agy` commands.
    ///
    /// Invariant:
    /// - When `query` is empty and `folded_manually_expanded == false`, conflicting/high-token
    ///   commands remain in `folded_commands` with `folded_visible == false`.
    /// - When `query` is non-empty, matching commands in `folded_commands` become visible
    ///   (`folded_visible == true`) so users can directly search and select `/swarm`, `/boost`, etc.
    pub fn build(
        query: &str,
        templates: &[SlashPromptTemplate],
        agy_commands: &[AgySlashCommand],
        agy_source: AgyCommandsSource,
        folded_manually_expanded: bool,
    ) -> Self {
        Self::build_unified(
            query,
            None,
            templates,
            &[],
            &[],
            agy_commands,
            agy_source,
            false,
            folded_manually_expanded,
        )
    }

    /// Builds the unified `/` menu projection aggregating local templates, installed skills,
    /// active harness built-in/protocol commands, and `agy` live/cached ACP commands (`WO-009`).
    ///
    /// Deduplication invariant:
    /// - Skills are deduplicated case-insensitively (`Workspace` overrides user-level).
    /// - Harness built-in commands and non-folded `agy` commands whose names already appear in
    ///   `skills` are deduplicated so the same skill is never shown twice.
    #[allow(clippy::too_many_arguments)]
    pub fn build_unified(
        query: &str,
        active_harness: Option<HarnessKind>,
        templates: &[SlashPromptTemplate],
        skills: &[SlashSkillEntry],
        harness_commands: &[HarnessSlashCommand],
        agy_commands: &[AgySlashCommand],
        agy_source: AgyCommandsSource,
        is_scanning_skills: bool,
        folded_manually_expanded: bool,
    ) -> Self {
        let q = normalize_slash_command_name(query).to_ascii_lowercase();
        let has_query = !q.is_empty();

        let mut local_matches: Vec<((u8, u32), &SlashPromptTemplate)> = templates
            .iter()
            .filter_map(|tpl| {
                match_rank(&q, &tpl.name, &tpl.description).map(|rank| (rank, tpl))
            })
            .collect();
        local_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });
        let local_templates = local_matches.into_iter().map(|(_, t)| t.clone()).collect();

        let mut input_skills_seen: BTreeSet<String> = BTreeSet::new();
        let mut matched_skill_names: BTreeSet<String> = BTreeSet::new();
        let mut skill_matches: Vec<((u8, u32), bool, &SlashSkillEntry)> = Vec::new();
        for skill in skills {
            let key = skill.name.to_ascii_lowercase();
            if key.is_empty() || !input_skills_seen.insert(key.clone()) {
                continue;
            }
            if let Some(rank) = match_rank(&q, &skill.name, &skill.description) {
                matched_skill_names.insert(key);
                let non_workspace = skill.source != SlashSkillSource::Workspace;
                skill_matches.push((rank, non_workspace, skill));
            }
        }
        skill_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.name.to_ascii_lowercase().cmp(&b.2.name.to_ascii_lowercase()))
        });
        let matched_skills: Vec<SlashSkillEntry> =
            skill_matches.into_iter().map(|(_, _, s)| s.clone()).collect();

        let mut input_harness_seen: BTreeSet<String> = BTreeSet::new();
        let mut matched_harness_names: BTreeSet<String> = BTreeSet::new();
        let mut harness_matches: Vec<((u8, u32), &HarnessSlashCommand)> = Vec::new();
        for cmd in harness_commands {
            let key = cmd.name.to_ascii_lowercase();
            if key.is_empty()
                || matched_skill_names.contains(&key)
                || !input_harness_seen.insert(key.clone())
            {
                continue;
            }
            if let Some(rank) = match_rank(&q, &cmd.name, &cmd.description) {
                matched_harness_names.insert(key);
                harness_matches.push((rank, cmd));
            }
        }
        harness_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });
        let matched_harness_commands: Vec<HarnessSlashCommand> =
            harness_matches.into_iter().map(|(_, c)| c.clone()).collect();

        let mut regular_matches: Vec<((u8, u32), &AgySlashCommand)> = Vec::new();
        let mut folded_matches: Vec<((u8, u32), &AgySlashCommand)> = Vec::new();
        for cmd in agy_commands {
            let key = cmd.name.to_ascii_lowercase();
            if !cmd.is_folded_by_default()
                && (matched_skill_names.contains(&key) || matched_harness_names.contains(&key))
            {
                continue;
            }
            let Some(rank) = match_rank(&q, &cmd.name, &cmd.description) else {
                continue;
            };
            if cmd.is_folded_by_default() {
                folded_matches.push((rank, cmd));
            } else {
                regular_matches.push((rank, cmd));
            }
        }
        regular_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });
        folded_matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.name.to_ascii_lowercase().cmp(&b.1.name.to_ascii_lowercase()))
        });

        let agy_commands: Vec<AgySlashCommand> =
            regular_matches.into_iter().map(|(_, c)| c.clone()).collect();
        let folded_commands: Vec<AgySlashCommand> =
            folded_matches.into_iter().map(|(_, c)| c.clone()).collect();
        let folded_visible = !folded_commands.is_empty() && (has_query || folded_manually_expanded);

        Self {
            query: q,
            active_harness,
            agy_source,
            local_templates,
            skills: matched_skills,
            harness_commands: matched_harness_commands,
            agy_commands,
            folded_commands,
            folded_visible,
            is_scanning_skills,
        }
    }

    /// Returns the flat ordered list of currently selectable items for Up/Down/Enter/Tab navigation.
    pub fn selectable_items(&self) -> Vec<SlashMenuItem> {
        let mut items = Vec::with_capacity(
            self.local_templates.len()
                + self.skills.len()
                + self.harness_commands.len()
                + self.agy_commands.len()
                + if self.folded_visible {
                    self.folded_commands.len()
                } else {
                    0
                },
        );
        for tpl in &self.local_templates {
            items.push(SlashMenuItem::LocalTemplate(tpl.clone()));
        }
        for skill in &self.skills {
            items.push(SlashMenuItem::Skill(skill.clone()));
        }
        for cmd in &self.harness_commands {
            items.push(SlashMenuItem::HarnessCommand(cmd.clone()));
        }
        for cmd in &self.agy_commands {
            items.push(SlashMenuItem::AgyCommand {
                command: cmd.clone(),
                folded: false,
            });
        }
        if self.folded_visible {
            for cmd in &self.folded_commands {
                items.push(SlashMenuItem::AgyCommand {
                    command: cmd.clone(),
                    folded: true,
                });
            }
        }
        items
    }

    pub fn is_empty(&self) -> bool {
        self.local_templates.is_empty()
            && self.skills.is_empty()
            && self.harness_commands.is_empty()
            && self.agy_commands.is_empty()
            && self.folded_commands.is_empty()
    }
}

fn match_rank(query_lower: &str, name: &str, description: &str) -> Option<(u8, u32)> {
    if query_lower.is_empty() {
        return Some((0, 0));
    }
    let name_lower = name.to_ascii_lowercase();
    if name_lower == query_lower {
        return Some((0, 0));
    }
    if name_lower.starts_with(query_lower) {
        return Some((1, name_lower.len().min(u32::MAX as usize) as u32));
    }
    if let Some(pos) = name_lower.find(query_lower) {
        return Some((2, pos.min(u32::MAX as usize) as u32));
    }
    if let Some(fuzzy_score) = fuzzy_match_score(query_lower, &name_lower) {
        return Some((3, fuzzy_score));
    }
    let desc_lower = description.to_ascii_lowercase();
    if let Some(pos) = desc_lower.find(query_lower) {
        return Some((4, pos.min(u32::MAX as usize) as u32));
    }
    None
}

/// Outcome returned when applying a [`SlashPromptTemplate`] to the composer dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplySlashTemplateOutcome {
    pub body: String,
    pub applied_harness: Option<HarnessKind>,
    pub applied_model: Option<String>,
    pub applied_thinking: Option<ThinkingLevel>,
    /// Optional non-blocking notice (e.g. when a template specifies a different harness while
    /// composing inside an existing thread whose harness is fixed).
    pub notice: Option<String>,
}

/// Pure keyboard decision function for the `/` completion overlay protecting Microsoft Pinyin IME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashKeyAction {
    /// IME is composing or slash overlay is closed: never intercept.
    PassThrough,
    MovePrev,
    MoveNext,
    AcceptSelected,
    Dismiss,
}

/// Determines how a keydown event should be handled when the `/` overlay may be active.
///
/// Precedence invariant: `is_composing == true` ALWAYS returns [`SlashKeyAction::PassThrough`].
pub fn decide_slash_key_action(
    slash_menu_open: bool,
    is_composing: bool,
    has_selectable_items: bool,
    key: &str,
    shift_held: bool,
    ctrl_or_alt_held: bool,
) -> SlashKeyAction {
    if !slash_menu_open || is_composing || ctrl_or_alt_held {
        return SlashKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("escape") {
        return SlashKeyAction::Dismiss;
    }
    if !has_selectable_items {
        return SlashKeyAction::PassThrough;
    }
    if key.eq_ignore_ascii_case("up") {
        SlashKeyAction::MovePrev
    } else if key.eq_ignore_ascii_case("down") {
        SlashKeyAction::MoveNext
    } else if key.eq_ignore_ascii_case("tab") || (key.eq_ignore_ascii_case("enter") && !shift_held)
    {
        SlashKeyAction::AcceptSelected
    } else {
        SlashKeyAction::PassThrough
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folded_commands_hidden_by_default_but_matchable_via_search() {
        let cmds = vec![
            AgySlashCommand::new("plan", "Enter plan mode", None),
            AgySlashCommand::new("compact", "Compact context", None),
            AgySlashCommand::new("swarm", "Launch multi-agent swarm", None),
            AgySlashCommand::new("teamwork", "Start teamwork mode", None),
            AgySlashCommand::new("run-workflow", "Run python workflow", None),
            AgySlashCommand::new("boost", "Deep multi-perspective boost", None),
        ];

        // Browse mode (empty query, folded not expanded): all 4 high-cost commands stay folded.
        let browse = SlashMenuProjection::build(
            "",
            &[],
            &cmds,
            AgyCommandsSource::WorkspaceCache,
            false,
        );
        assert_eq!(browse.agy_commands.len(), 2);
        assert_eq!(browse.folded_commands.len(), 4);
        assert!(!browse.folded_visible);
        let visible_items = browse.selectable_items();
        let visible_names: Vec<&str> = visible_items
            .iter()
            .map(SlashMenuItem::command_name)
            .collect();
        assert_eq!(visible_names, vec!["compact", "plan"]);

        // Explicit search hits each folded command directly!
        for target in DEFAULT_FOLDED_AGY_COMMANDS {
            let search = SlashMenuProjection::build(
                target,
                &[],
                &cmds,
                AgyCommandsSource::WorkspaceCache,
                false,
            );
            assert!(
                search.folded_visible,
                "explicit search for '{target}' must auto-expand folded match"
            );
            let search_items = search.selectable_items();
            let hits: Vec<&str> = search_items
                .iter()
                .map(SlashMenuItem::command_name)
                .collect();
            assert!(
                hits.contains(target),
                "expected '{target}' in search hits, got {hits:?}"
            );
        }
    }

    #[test]
    fn template_frontmatter_and_json_strictly_enforce_3_fields_and_reject_roles_fields() {
        let valid_md = "---\nharness: agy\nmodel: gemini-4-neon\nthinking: high\n---\n\n请按架构清单逐项评审当前变更。";
        let tpl = parse_slash_template_markdown("review", "代码评审", valid_md)
            .expect("valid 3-field template");
        assert_eq!(tpl.name, "review");
        assert_eq!(tpl.harness, Some(HarnessKind::Agy));
        assert_eq!(tpl.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(tpl.thinking, Some(ThinkingLevel::High));
        assert_eq!(tpl.body, "请按架构清单逐项评审当前变更。");

        // Round-trip formatting preserves all 3 fields cleanly.
        let formatted = format_slash_template_markdown(&tpl);
        let reparsed = parse_slash_template_markdown("review", "代码评审", &formatted)
            .expect("round-trip parse");
        assert_eq!(reparsed, tpl);

        // Reject Roles-style fields in Markdown frontmatter.
        for forbidden in [
            "avatar: builtin:otter",
            "persona: strict reviewer",
            "role: architect",
            "inherits: base-role",
            "accentColor: amber",
            "system_prompt: override",
        ] {
            let bad_md = format!("---\nharness: codex\n{forbidden}\n---\n\n正文");
            let err = parse_slash_template_markdown("bad", "", &bad_md)
                .expect_err("must reject non-3-field header");
            assert!(
                err.contains("仅支持可选 3 字段"),
                "unexpected error for `{forbidden}`: {err}"
            );
        }

        // Reject Roles-style fields in JSON deserialization as well.
        let bad_json = serde_json::json!({
            "name": "bad-role",
            "body": "hello",
            "harness": "Agy",
            "avatar": "builtin:cat",
            "persona": "cat"
        });
        assert!(parse_slash_template_json(&bad_json).is_err());
    }

    #[test]
    fn slash_trigger_detection_and_ime_guard_rules() {
        assert_eq!(
            detect_slash_trigger("/sw", 3),
            Some(SlashTriggerMatch {
                start_byte: 0,
                end_byte: 3,
                query: "sw".into(),
            })
        );
        assert_eq!(
            detect_slash_trigger("请运行 /boost", "请运行 /boost".len()),
            Some(SlashTriggerMatch {
                start_byte: "请运行 ".len(),
                end_byte: "请运行 /boost".len(),
                query: "boost".into(),
            })
        );
        assert_eq!(detect_slash_trigger("https://example.com/path", 24), None);
        assert_eq!(detect_slash_trigger("//comment", 9), None);

        // IME composing ALWAYS passes through even when slash menu is open!
        for key in ["enter", "tab", "up", "down", "escape"] {
            assert_eq!(
                decide_slash_key_action(true, true, true, key, false, false),
                SlashKeyAction::PassThrough,
                "IME composing must never be intercepted on key `{key}`"
            );
        }
        assert_eq!(
            decide_slash_key_action(true, false, true, "enter", false, false),
            SlashKeyAction::AcceptSelected
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "enter", true, false),
            SlashKeyAction::PassThrough
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "tab", false, false),
            SlashKeyAction::AcceptSelected
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "up", false, false),
            SlashKeyAction::MovePrev
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "down", false, false),
            SlashKeyAction::MoveNext
        );
        assert_eq!(
            decide_slash_key_action(true, false, true, "escape", false, false),
            SlashKeyAction::Dismiss
        );
    }

    #[test]
    fn wo_009_skill_markdown_frontmatter_parsing_handles_multiline_quotes_and_fallbacks() {
        // 1. YAML folded block scalar (`description: >`) with CRLF + BOM.
        let folded_md = "\u{feff}---\r\nname: workorder\r\ndescription: >\r\n  焚决工单系统：以 .workorders 管理工单，\r\n  支持派工与验收。\r\n---\r\n\r\n# 正文";
        let parsed = parse_skill_markdown(
            "dir-fallback",
            folded_md,
            SlashSkillSource::UserAgents,
            Some("C:\\Users\\demo\\.agents\\skills\\workorder\\SKILL.md".into()),
        )
        .expect("parse folded YAML skill");
        assert_eq!(parsed.name, "workorder");
        assert_eq!(
            parsed.description,
            "焚决工单系统：以 .workorders 管理工单， 支持派工与验收。"
        );
        assert_eq!(parsed.source, SlashSkillSource::UserAgents);
        assert_eq!(parsed.display_command(), "/workorder");

        // 2. Quoted single-line name & description with extra unknown fields ignored gracefully.
        let quoted_md = "---\nname: \"cocos-offline-prefab\"\ndescription: 'Query Cocos Creator 3.8.2 assets'\nlicense: MIT\n---\n";
        let parsed2 = parse_skill_markdown("ignored", quoted_md, SlashSkillSource::UserGemini, None)
            .expect("parse quoted skill");
        assert_eq!(parsed2.name, "cocos-offline-prefab");
        assert_eq!(parsed2.description, "Query Cocos Creator 3.8.2 assets");

        // 3. Missing frontmatter falls back cleanly to directory name + first body line.
        let plain_md = "# Systematic Debugging\nReproduce before fixing.";
        let parsed3 =
            parse_skill_markdown("systematic-debugging", plain_md, SlashSkillSource::Workspace, None)
                .expect("parse fallback skill");
        assert_eq!(parsed3.name, "systematic-debugging");
        assert_eq!(parsed3.description, "Systematic Debugging");

        // 4. Frontmatter closed at EOF without trailing newline and without `description:` must NOT
        //    leak frontmatter lines such as `name: ...` into `description`.
        let eof_frontmatter = "---\nname: minimal-skill\n---";
        let parsed4 =
            parse_skill_markdown("fallback", eof_frontmatter, SlashSkillSource::Workspace, None)
                .expect("parse eof frontmatter");
        assert_eq!(parsed4.name, "minimal-skill");
        assert_eq!(parsed4.description, "");
    }

    #[test]
    fn wo_009_skill_directory_scan_deduplicates_workspace_over_user_and_degrades_safely() {
        let unique = format!(
            "gpui-wb-wo009-skills-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let root = std::env::temp_dir().join(unique);
        let ws = root.join("workspace");
        let home = root.join("home");

        // Missing directories degrade safely to empty vec.
        let missing_roots = default_skill_scan_roots(Some(&ws), Some(&home));
        assert!(scan_skills_in_roots(&missing_roots).is_empty());

        // Create workspace-level and user-level skills with intentional overlap (`workorder`).
        let ws_wo = ws.join(".agents").join("skills").join("workorder");
        let ws_local = ws.join(".codex").join("skills").join("repo-audit");
        let user_wo = home.join(".agents").join("skills").join("workorder");
        let user_gemini = home.join(".gemini").join("skills").join("cocos-offline-prefab");
        let hidden_dir = home.join(".codex").join("skills").join(".system");
        for dir in [&ws_wo, &ws_local, &user_wo, &user_gemini, &hidden_dir] {
            std::fs::create_dir_all(dir).expect("create skill dir");
        }
        std::fs::write(
            ws_wo.join("SKILL.md"),
            "---\nname: workorder\ndescription: Workspace override workorder\n---\n",
        )
        .unwrap();
        std::fs::write(
            ws_local.join("SKILL.md"),
            "---\nname: repo-audit\ndescription: Audit repository invariants\n---\n",
        )
        .unwrap();
        std::fs::write(
            user_wo.join("SKILL.md"),
            "---\nname: workorder\ndescription: Global workorder\n---\n",
        )
        .unwrap();
        std::fs::write(
            user_gemini.join("SKILL.md"),
            "---\nname: cocos-offline-prefab\ndescription: Cocos offline prefab helper\n---\n",
        )
        .unwrap();
        std::fs::write(
            hidden_dir.join("SKILL.md"),
            "---\nname: hidden-sys\ndescription: Should be skipped\n---\n",
        )
        .unwrap();

        let scanned = scan_skills_in_roots(&default_skill_scan_roots(Some(&ws), Some(&home)));
        let names: Vec<&str> = scanned.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["repo-audit", "workorder", "cocos-offline-prefab"]);
        let wo = scanned.iter().find(|s| s.name == "workorder").unwrap();
        assert_eq!(wo.source, SlashSkillSource::Workspace);
        assert_eq!(wo.description, "Workspace override workorder");
        let cocos = scanned
            .iter()
            .find(|s| s.name == "cocos-offline-prefab")
            .unwrap();
        assert_eq!(cocos.source, SlashSkillSource::UserGemini);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wo_009_unified_projection_fuzzy_filter_dedup_and_harness_skill_invocation() {
        // Transport honesty: Codex / Pi / Agy do not expose hardcoded unverified TUI commands.
        assert!(builtin_slash_commands_for_harness(HarnessKind::Codex).is_empty());
        assert!(builtin_slash_commands_for_harness(HarnessKind::Pi).is_empty());
        assert!(builtin_slash_commands_for_harness(HarnessKind::Agy).is_empty());

        let skills = vec![
            SlashSkillEntry::new(
                "test-driven-development",
                "先建立失败测试再实现功能",
                SlashSkillSource::UserAgents,
                None,
            ),
            SlashSkillEntry::new(
                "grill-me",
                "Clarify requirements via interview",
                SlashSkillSource::UserAgents,
                None,
            ),
            SlashSkillEntry::new(
                "workorder",
                "工单系统派工与验收",
                SlashSkillSource::Workspace,
                None,
            ),
        ];
        let agy_cached = vec![
            AgySlashCommand::new("grill-me", "ACP 交互式追问模式", None),
            AgySlashCommand::new("plan", "进入规划模式", Some("[goal]".into())),
        ];
        // On browse, `grill-me` appears in both skills and agy cache -> deduplicated in favor of skills.
        let browse = SlashMenuProjection::build_unified(
            "",
            Some(HarnessKind::Agy),
            &[],
            &skills,
            &[],
            &agy_cached,
            AgyCommandsSource::WorkspaceCache,
            false,
            false,
        );
        assert_eq!(browse.skills.len(), 3);
        assert!(
            !browse.agy_commands.iter().any(|c| c.name == "grill-me"),
            "duplicate grill-me must not appear twice across skills and agy commands"
        );
        assert!(browse.agy_commands.iter().any(|c| c.name == "plan"));

        // Description-only hit on an ACP command whose same-named skill did NOT match must NOT be masked!
        let desc_only = SlashMenuProjection::build_unified(
            "追问",
            Some(HarnessKind::Agy),
            &[],
            &skills,
            &[],
            &agy_cached,
            AgyCommandsSource::WorkspaceCache,
            false,
            false,
        );
        assert!(desc_only.skills.is_empty());
        assert_eq!(desc_only.agy_commands.len(), 1);
        assert_eq!(desc_only.agy_commands[0].name, "grill-me");

        // Subsequence fuzzy filter: `tdd` matches `test-driven-development`!
        let fuzzy = SlashMenuProjection::build_unified(
            "tdd",
            Some(HarnessKind::Codex),
            &[],
            &skills,
            &[],
            &[],
            AgyCommandsSource::Empty,
            false,
            false,
        );
        assert_eq!(fuzzy.skills.len(), 1);
        assert_eq!(fuzzy.skills[0].name, "test-driven-development");

        // Description filter: Chinese keyword matches skill description.
        let zh = SlashMenuProjection::build_unified(
            "工单",
            Some(HarnessKind::Pi),
            &[],
            &skills,
            &[],
            &[],
            AgyCommandsSource::Empty,
            false,
            false,
        );
        assert_eq!(zh.skills.len(), 1);
        assert_eq!(zh.skills[0].name, "workorder");

        // Harness-specific skill invocation text formatting.
        assert_eq!(
            format_skill_invocation_text(HarnessKind::Codex, "workorder", ""),
            "$workorder"
        );
        assert_eq!(
            format_skill_invocation_text(HarnessKind::Codex, "/workorder", "查看看板"),
            "$workorder 查看看板"
        );
        assert_eq!(
            format_skill_invocation_text(HarnessKind::Pi, "workorder", "查看看板"),
            "/skill:workorder 查看看板"
        );
        assert_eq!(
            format_skill_invocation_text(HarnessKind::Agy, "workorder", "查看看板"),
            "/workorder 查看看板"
        );
    }

    #[test]
    fn wo173_expand_inline_skill_tokens_for_codex_pi_agy_single_and_multiple() {
        // 1. Single leading skill expands byte-identically to legacy `format_skill_invocation_text`.
        let leading = "/workorder 查看看板";
        let lead_tok = DraftInlineToken {
            start: 0,
            end: "/workorder".len(),
            id: inline_skill_token_id(SlashSkillSource::Workspace, "workorder"),
            text: "/workorder".into(),
            label: "/workorder".into(),
        };
        assert_eq!(
            expand_inline_skill_tokens_for_harness(leading, &[lead_tok.clone()], HarnessKind::Codex),
            format_skill_invocation_text(HarnessKind::Codex, "workorder", "查看看板")
        );
        assert_eq!(
            expand_inline_skill_tokens_for_harness(leading, &[lead_tok.clone()], HarnessKind::Pi),
            format_skill_invocation_text(HarnessKind::Pi, "workorder", "查看看板")
        );
        assert_eq!(
            expand_inline_skill_tokens_for_harness(leading, &[lead_tok], HarnessKind::Agy),
            format_skill_invocation_text(HarnessKind::Agy, "workorder", "查看看板")
        );

        // 2. Multiple mid-sentence skills preserve natural prose order across all 3 harnesses.
        let text = "先用 /systematic-debugging 定位，再用 /test-driven-development 补测试";
        let s1 = text.find("/systematic-debugging").unwrap();
        let s2 = text.find("/test-driven-development").unwrap();
        let tokens = vec![
            DraftInlineToken {
                start: s2,
                end: s2 + "/test-driven-development".len(),
                id: inline_skill_token_id(SlashSkillSource::UserAgents, "test-driven-development"),
                text: "/test-driven-development".into(),
                label: "/test-driven-development".into(),
            },
            DraftInlineToken {
                start: s1,
                end: s1 + "/systematic-debugging".len(),
                id: inline_skill_token_id(SlashSkillSource::Workspace, "systematic-debugging"),
                text: "/systematic-debugging".into(),
                label: "/systematic-debugging".into(),
            },
        ];
        assert_eq!(
            expand_inline_skill_tokens_for_harness(text, &tokens, HarnessKind::Codex),
            "先用 $systematic-debugging 定位，再用 $test-driven-development 补测试"
        );
        assert_eq!(
            expand_inline_skill_tokens_for_harness(text, &tokens, HarnessKind::Pi),
            "先用 /skill:systematic-debugging 定位，再用 /skill:test-driven-development 补测试"
        );
        assert_eq!(
            expand_inline_skill_tokens_for_harness(text, &tokens, HarnessKind::Agy),
            "先用 /systematic-debugging 定位，再用 /test-driven-development 补测试"
        );

        // 3. Out-of-bounds, mismatched, or non-skill tokens degrade safely without panic.
        let broken = vec![
            DraftInlineToken {
                start: 999,
                end: 1005,
                id: inline_skill_token_id(SlashSkillSource::Workspace, "ghost"),
                text: "/ghost".into(),
                label: "/ghost".into(),
            },
            DraftInlineToken {
                start: s1,
                end: s1 + "/systematic-debugging".len(),
                id: "file:src/main.rs".into(),
                text: "/systematic-debugging".into(),
                label: "/systematic-debugging".into(),
            },
            DraftInlineToken {
                start: s1,
                end: s1 + 3,
                id: inline_skill_token_id(SlashSkillSource::Workspace, "wrong"),
                text: "/wrong".into(),
                label: "/wrong".into(),
            },
        ];
        assert_eq!(
            expand_inline_skill_tokens_for_harness(text, &broken, HarnessKind::Codex),
            text
        );
    }

    #[test]
    fn wo173_trailing_space_and_slash_trigger_token_overlap_guards() {
        // Trailing space anti-double-space rules.
        assert_eq!(
            decide_trailing_space_after_inline_token("/workorder", "/workorder".len()),
            TrailingSpaceAction::InsertSpace
        );
        assert_eq!(
            decide_trailing_space_after_inline_token("/workorder next", "/workorder".len()),
            TrailingSpaceAction::AdvanceTo("/workorder ".len())
        );
        assert_eq!(
            decide_trailing_space_after_inline_token("/workorder\nnext", "/workorder".len()),
            TrailingSpaceAction::InsertSpace
        );

        // Cursor returning to right edge of confirmed token must be suppressed as overlapping.
        let text = "/workorder 查看";
        let tr = detect_slash_trigger(text, "/workorder".len()).expect("detects /workorder");
        let existing_token_range = 0.."/workorder".len();
        assert!(slash_trigger_overlaps_token_ranges(&tr, [&existing_token_range]));

        // A brand-new `/tdd` typed after a space does NOT overlap the earlier token.
        let text2 = "/workorder /tdd";
        let tr2 = detect_slash_trigger(text2, text2.len()).expect("detects /tdd");
        assert!(!slash_trigger_overlaps_token_ranges(&tr2, [&existing_token_range]));

        // Source code round-trip & token id parse.
        for src in [
            SlashSkillSource::Workspace,
            SlashSkillSource::UserAgents,
            SlashSkillSource::UserGemini,
            SlashSkillSource::UserCodex,
            SlashSkillSource::UserPi,
        ] {
            let id = inline_skill_token_id(src, "workorder");
            assert_eq!(parse_inline_skill_token_id(&id), Some((Some(src), "workorder")));
            assert_eq!(SlashSkillSource::from_code(src.code()), Some(src));
        }
    }

    #[test]
    fn wo173_user_message_skill_highlight_ranges_respects_code_and_env_guards() {
        let mut known = BTreeSet::new();
        known.insert("workorder".to_string());
        known.insert("systematic-debugging".to_string());

        let msg = concat!(
            "先用 $workorder 和 /skill:systematic-debugging，再跑 /workorder。\n",
            "行内代码 `$workorder` `/skill:workorder` `/workorder` 与 $PATH $100 $x$ /workorder/sub 不高亮\n",
            "```bash\n",
            "$workorder /skill:systematic-debugging /workorder\n",
            "```\n",
            "结尾 /skill:grill-me"
        );
        let ranges = find_user_message_skill_highlight_ranges(msg, &known);
        let matched: Vec<&str> = ranges.iter().map(|r| &msg[r.clone()]).collect();
        assert_eq!(
            matched,
            vec![
                "$workorder",
                "/skill:systematic-debugging",
                "/workorder",
                "/skill:grill-me",
            ]
        );
    }
}
