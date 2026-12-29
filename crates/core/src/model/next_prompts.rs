//! Sideband composer next-prompt prediction (`WO-166`) plus legacy SB1 sanitization.
//!
//! Legacy `[SB1]` wire injection is permanently retired on new turns; `strip_prediction_instruction`
//! and `sanitize_complete` / `PredictionFilter` remain active solely to clean historical logs.
use std::collections::VecDeque;

use super::HarnessKind;
use super::transcript::{
    TranscriptItem, is_fence_close, is_system_watch_wake_message, parse_fence_open,
};
use crate::store::{ThreadCreationMeta, ThreadLineage};
#[cfg(test)]
use ring::rand::{SecureRandom, SystemRandom};

const OPEN: &str = "⟦SB1:";
const CLOSE: &str = "⟦/SB1⟧";
const MAX_BYTES: usize = 1024;
const INSTRUCTION_START: &str = "\n\n[SB1]\n";
const INSTRUCTION_END: &str = "\n[/SB1]";

/// Default number of tail user/assistant lines included in sideband prediction context (`WO-166`).
pub const DEFAULT_PREDICTION_MAX_CONTEXT_MESSAGES: usize = 8;
/// Default character cap per conversation line (`WO-166`, 70% head + 25% tail clipping).
pub const DEFAULT_PREDICTION_MAX_MESSAGE_CHARS: usize = 600;
/// Default target length hint in characters/words for one predicted instruction (`WO-166`).
pub const DEFAULT_PREDICTION_MAX_SUGGESTION_CHARS: usize = 32;
/// Hard wall-clock timeout (ms) for one sideband prediction invocation (`WO-166`).
pub const DEFAULT_PREDICTION_TIMEOUT_MS: u64 = 20_000;
/// Bounded LRU cache capacity for sideband composer predictions (`WO-166`).
pub const DEFAULT_PREDICTION_CACHE_LIMIT: usize = 64;
/// Cache TTL (ms) for sideband composer predictions (`WO-166`).
pub const DEFAULT_PREDICTION_CACHE_TTL_MS: i64 = 60_000;

pub(crate) struct PredictionRequest {
    pub nonce: String,
    pub user_item_id: String,
    pub user_item_seq: i64,
}

#[cfg(test)]
impl PredictionRequest {
    pub fn new(user_item_id: &str, user_item_seq: i64) -> Option<Self> {
        let mut bytes = [0; 8];
        SystemRandom::new().fill(&mut bytes).ok()?;
        Some(Self {
            nonce: format!("{:016x}", u64::from_be_bytes(bytes)),
            user_item_id: user_item_id.to_owned(),
            user_item_seq,
        })
    }

    pub fn wire_prompt(&self, prompt: &str) -> String {
        format!("{prompt}{}", build_prediction_instruction(&self.nonce))
    }
}

/// Authoritative eligibility gate for sideband composer prediction (`WO-166`):
/// only user-initiated top-level threads (never delegated children, scheduled tasks,
/// automations, read-only review threads, or actively running/busy threads).
pub(crate) fn sideband_prediction_eligible(
    meta: &ThreadCreationMeta,
    lineage: &ThreadLineage,
    db_confirmed_delegated_child: bool,
    busy_or_pending: bool,
    is_readonly_review: bool,
) -> bool {
    meta.creation_origin.is_user_initiated()
        && meta.automation_id.is_none()
        && meta.automation_run_id.is_none()
        && lineage.parent_thread_id.is_none()
        && lineage.delegation_request_id.is_none()
        && !db_confirmed_delegated_child
        && !busy_or_pending
        && !is_readonly_review
}

#[cfg(test)]
pub(crate) fn eligible(
    requested_by_user: bool,
    meta: &ThreadCreationMeta,
    lineage: &ThreadLineage,
    db_confirmed_delegated_child: bool,
    steer_or_compacting: bool,
    content: &str,
) -> bool {
    requested_by_user
        && sideband_prediction_eligible(
            meta,
            lineage,
            db_confirmed_delegated_child,
            steer_or_compacting,
            false,
        )
        && !content.split_whitespace().next().is_some_and(|first| {
            first
                .strip_prefix('/')
                .is_some_and(|name| !super::slash::has_command_path_separator(name))
        })
}

/// Clips one message to `limit` Unicode scalar values keeping 70% head + ` … ` + 25% tail,
/// matching `dsh-predict`'s `clip()` helper (`WO-166`).
pub fn clip_prediction_message(text: &str, limit: usize) -> String {
    if limit == 0 {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_owned();
    }
    let head = ((limit as f64 * 0.7).floor() as usize).max(1);
    let tail = ((limit as f64 * 0.25).floor() as usize).max(1);
    if limit < 6 || head.saturating_add(tail).saturating_add(3) >= chars.len() {
        return chars.into_iter().take(limit).collect();
    }
    let mut out = String::with_capacity(limit.saturating_mul(3));
    for ch in &chars[..head] {
        out.push(*ch);
    }
    out.push_str(" … ");
    for ch in &chars[chars.len() - tail..] {
        out.push(*ch);
    }
    out
}

/// Renders the tail of a conversation transcript as compact role-labelled lines aligned with
/// `dsh-predict`'s `buildTranscript()` (`WO-166`):
/// - At most `max_messages` (default 8) tail user/assistant messages;
/// - Each message clipped to `<= max_message_chars` (default 600) with 70% head + 25% tail;
/// - Deduplicated tool call names attached as `（调用工具：...）`;
/// - Optional working directory prefix `工作目录：<cwd>`.
/// Returns an empty string when no user/assistant conversation content exists.
pub fn build_prediction_transcript(
    items: &[TranscriptItem],
    cwd: Option<&str>,
    max_messages: usize,
    max_message_chars: usize,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut pending_assistant_texts: Vec<String> = Vec::new();
    let mut pending_assistant_tools: Vec<String> = Vec::new();

    let flush_assistant = |lines: &mut Vec<String>,
                           texts: &mut Vec<String>,
                           tools: &mut Vec<String>| {
        let joined = texts.join("\n");
        let text = joined.trim();
        if text.is_empty() && tools.is_empty() {
            texts.clear();
            tools.clear();
            return;
        }
        let clipped = clip_prediction_message(text, max_message_chars);
        let tool_note = if tools.is_empty() {
            String::new()
        } else {
            format!("（调用工具：{}）", tools.join("、"))
        };
        lines.push(format!("助手: {clipped}{tool_note}"));
        texts.clear();
        tools.clear();
    };

    for item in items {
        match item {
            TranscriptItem::UserMessage { content, .. } => {
                flush_assistant(
                    &mut lines,
                    &mut pending_assistant_texts,
                    &mut pending_assistant_tools,
                );
                if is_system_watch_wake_message(content) {
                    continue;
                }
                let cleaned =
                    sanitize_complete(&strip_prediction_instruction(content), None).visible_text;
                let trimmed = cleaned.trim();
                if trimmed.is_empty() {
                    continue;
                }
                lines.push(format!(
                    "用户: {}",
                    clip_prediction_message(trimmed, max_message_chars)
                ));
            }
            TranscriptItem::AssistantMessage { content, .. } => {
                let cleaned = sanitize_complete(content, None).visible_text;
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    pending_assistant_texts.push(trimmed.to_owned());
                }
            }
            TranscriptItem::ToolCall(tool) => {
                let name = tool.tool_name.trim();
                if !name.is_empty() && !pending_assistant_tools.iter().any(|t| t == name) {
                    pending_assistant_tools.push(name.to_owned());
                }
            }
            TranscriptItem::Interaction { .. } | TranscriptItem::SystemNotice { .. } => {}
        }
    }
    flush_assistant(
        &mut lines,
        &mut pending_assistant_texts,
        &mut pending_assistant_tools,
    );

    if lines.is_empty() {
        return String::new();
    }
    let keep = max_messages.max(1);
    let start = lines.len().saturating_sub(keep);
    let tail = &lines[start..];
    let where_line = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|dir| format!("工作目录：{dir}\n\n"))
        .unwrap_or_default();
    format!(
        "{where_line}对话尾部：\n{}\n\n请只输出用户的下一条指令；没有就什么都不输出。",
        tail.join("\n")
    )
}

/// Concise system prompt for one sideband composer prediction call (`WO-166`, aligned with `dsh-predict`).
pub fn build_prediction_system_prompt(max_suggestion_chars: usize) -> String {
    let limit = max_suggestion_chars.max(8);
    [
        "你是一个编码智能体的「下一步指令预测器」。".to_string(),
        "阅读给出的对话尾部，预测用户此刻最可能直接发送的下一条指令。".to_string(),
        String::new(),
        "规则：".to_string(),
        "- 使用对话本身的语言（对话以中文为主就用中文，以英文为主就用英文）。".to_string(),
        format!("- 只输出一条指令：具体、可执行，不超过 {limit} 个汉字或 {limit} 个英文单词。"),
        "- 只输出指令本身：不要引号、不要编号、不要句末句号、不要解释、不要换行。".to_string(),
        "- 给出紧接着的下一步：运行或验证、修复报错、补充测试、继续实现、调整样式、打开结果。"
            .to_string(),
        "- 不要复述用户上一句，也不要给出与当前任务无关的通用建议。".to_string(),
        "- 只要对话里有具体的任务上下文，就给出你认为最可能的一条指令。".to_string(),
        "- 对话里没有具体任务（例如只有问候、闲聊、或话题刚结束）时，什么都不要输出，不要编造任务。"
            .to_string(),
        "- 不要输出 NONE、无、N/A 之类的占位字样。".to_string(),
    ]
    .join("\n")
}

fn strip_leading_list_marker(input: &str) -> &str {
    let mut s = input.trim_start();
    loop {
        let prev = s;
        if let Some(rest) = s.strip_prefix(|c: char| matches!(c, '-' | '*' | '•')) {
            s = rest.trim_start();
            continue;
        }
        // Strip ordered list markers such as `1. `, `2、`, `3) `, `4）`.
        let digit_bytes = s
            .as_bytes()
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digit_bytes > 0 {
            let after_digits = &s[digit_bytes..];
            if let Some(rest) = after_digits.strip_prefix(|c: char| matches!(c, '.' | '、' | ')' | '）'))
            {
                s = rest.trim_start();
                continue;
            }
        }
        if s.len() == prev.len() {
            break;
        }
    }
    s
}

/// Cleans a raw sideband prediction response into at most one editable instruction (`WO-166`).
///
/// Strips numbering/bullets, outer quotes/brackets, trailing sentence periods, and rejects
/// placeholder tokens (`NONE`, `N/A`, `无`, `没有`, `无法预测`, etc.).
pub fn clean_prediction_suggestion(raw: &str, max_suggestion_chars: usize) -> Option<String> {
    const QUOTE_CHARS: &[char] = &[
        '"', '\'', '“', '”', '‘', '’', '`', '「', '」', '《', '》',
    ];
    let sanitized = sanitize_complete(raw, None).visible_text;
    let first_line = sanitized
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut value = strip_leading_list_marker(first_line)
        .trim_matches(QUOTE_CHARS)
        .trim()
        .to_owned();
    // Strip one more layer in case quotes wrapped a bullet (e.g. `"1. 跑测试"`).
    value = strip_leading_list_marker(&value)
        .trim_matches(QUOTE_CHARS)
        .trim()
        .to_owned();
    while value.ends_with('。') {
        value.pop();
    }
    if value.ends_with('.') && !value.ends_with("..") {
        value.pop();
    }
    let trimmed = value.trim_matches(QUOTE_CHARS).trim();
    if trimmed.is_empty()
        || trimmed.contains(OPEN)
        || trimmed.contains(CLOSE)
        || trimmed
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    let lower = trimmed
        .trim_end_matches(['.', '。', '!', '！'])
        .trim()
        .to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "" | "none"
            | "n/a"
            | "na"
            | "null"
            | "empty"
            | "nothing"
            | "无"
            | "没有"
            | "暂无"
            | "无法预测"
            | "什么都不输出"
            | "不输出"
            | "空回复"
            | "空"
    ) {
        return None;
    }
    let cap = max_suggestion_chars.saturating_mul(3).max(8);
    let out: String = trimmed.chars().take(cap).collect();
    let out = out.trim().to_owned();
    (!out.is_empty()).then_some(out)
}

/// Cache key indexing one sideband composer prediction entry (`WO-166`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PredictionCacheKey {
    pub thread_id: String,
    pub last_item_seq: i64,
    pub harness: HarnessKind,
    pub model_id: String,
}

impl PredictionCacheKey {
    pub fn new(
        thread_id: impl Into<String>,
        last_item_seq: i64,
        harness: HarnessKind,
        model_id: Option<&str>,
    ) -> Self {
        Self {
            thread_id: thread_id.into(),
            last_item_seq,
            harness,
            model_id: model_id.map(str::trim).unwrap_or_default().to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PredictionCacheEntry {
    suggestion: Option<String>,
    stored_at_ms: i64,
}

/// Bounded 64-entry LRU cache with 60s TTL for sideband composer predictions (`WO-166`).
#[derive(Debug, Clone)]
pub struct PredictionResultCache {
    capacity: usize,
    ttl_ms: i64,
    entries: VecDeque<(PredictionCacheKey, PredictionCacheEntry)>,
}

impl Default for PredictionResultCache {
    fn default() -> Self {
        Self::new(
            DEFAULT_PREDICTION_CACHE_LIMIT,
            DEFAULT_PREDICTION_CACHE_TTL_MS,
        )
    }
}

impl PredictionResultCache {
    pub fn new(capacity: usize, ttl_ms: i64) -> Self {
        Self {
            capacity: capacity.max(1),
            ttl_ms: ttl_ms.max(0),
            entries: VecDeque::with_capacity(capacity.clamp(1, 128)),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up `key` at `now_ms`. Promotes live hits to MRU; evicts expired hits.
    pub fn get(&mut self, key: &PredictionCacheKey, now_ms: i64) -> Option<Option<String>> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let (k, entry) = self.entries.remove(pos)?;
        if now_ms.saturating_sub(entry.stored_at_ms) >= self.ttl_ms {
            return None;
        }
        let result = entry.suggestion.clone();
        self.entries.push_back((k, entry));
        Some(result)
    }

    /// Stores one prediction outcome (including `None` when the model declined) and evicts any
    /// older `last_item_seq` entries belonging to the same thread plus LRU overflow above capacity.
    pub fn put(&mut self, key: PredictionCacheKey, suggestion: Option<String>, now_ms: i64) {
        self.entries.retain(|(existing, _)| {
            existing != &key
                && !(existing.thread_id == key.thread_id
                    && existing.last_item_seq < key.last_item_seq)
        });
        self.entries.push_back((
            key,
            PredictionCacheEntry {
                suggestion,
                stored_at_ms: now_ms,
            },
        ));
        while self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
    }

    pub fn invalidate_thread(&mut self, thread_id: &str) {
        self.entries
            .retain(|(existing, _)| existing.thread_id != thread_id);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn valid_nonce(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn build_prediction_instruction(nonce: &str) -> String {
    if !valid_nonce(nonce) {
        return String::new();
    }
    format!(
        r#"{INSTRUCTION_START}仅本轮预测用户下句。沿用用户叫法和口吻，每句含具体细节。最可能的在前，通常2句，每类至多1句，每句≤40字：
接着说：问进度、看效果、确认加要求或收单
问清楚：要白话、例子、实测或纠偏
往前推：接下一步交付，按需分工
术语只在贴切、省话且点明做法时用。禁套话、虚构、擅自授权。纯代码、严格格式或无好建议则省略。仅在最终正文后另起一行，无分类标签：
⟦SB1:{nonce}⟧["…","…"]⟦/SB1⟧{INSTRUCTION_END}"#
    )
}

pub fn strip_prediction_instruction(prompt: &str) -> String {
    let trimmed = prompt.trim_end();
    if !trimmed.ends_with("[/SB1]") {
        return prompt.to_owned();
    }
    // Only strip the exact private suffix; a discussion of the markers is ordinary text.
    if let Some((_, tail)) = trimmed.rsplit_once(OPEN)
        && let Some((nonce, _)) = tail.split_once('⟧')
        && valid_nonce(nonce)
    {
        let instruction = build_prediction_instruction(nonce);
        if let Some(body) = trimmed
            .strip_suffix(&instruction)
            .or_else(|| trimmed.strip_suffix(&instruction.replace('\n', "\r\n")))
        {
            return body.to_owned();
        }
    }
    prompt.to_owned()
}

/// Only for a compact native record explicitly flagged as truncated. A successful
/// full-text lookup replaces this fallback before import.
pub(crate) fn truncated_instruction_body(text: &str) -> Option<&str> {
    let (before, _) = text.rsplit_once("[SB1]")?;
    let body = before
        .strip_suffix("\n\n")
        .or_else(|| before.strip_suffix("\r\n\r\n"))?;
    // Compare the actual template, including a possibly partial random nonce.
    // Compact ACP logs can add an ellipsis at the truncation boundary.
    let fragment = text[body.len()..].trim_end_matches('…');
    let mut nonce = "0000000000000000".to_owned();
    if let Some((_, rest)) = fragment.split_once(OPEN) {
        let partial: String = rest.chars().take(16).collect();
        if !partial
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return None;
        }
        nonce.replace_range(..partial.len(), &partial);
    }
    let mut template = build_prediction_instruction(&nonce);
    if fragment.starts_with("\r\n") {
        template = template.replace('\n', "\r\n");
    }
    template.starts_with(fragment).then_some(body)
}

/// RPC diagnostics can quote wire text inline or with escaped line breaks. Strip
/// private tails before adding context or joining stderr lines. Never apply this
/// stricter rule to ordinary assistant messages or user input.
pub(crate) fn clean_diagnostic(text: &str) -> String {
    // Retain unrelated diagnostic lines after a standalone frame. Inline and
    // JSON-escaped echoes have no reliable body boundary, so discard their tail.
    let mut cleaned = sanitize_complete(text, None).visible_text;
    if let Some(end) = ["[SB1]", "[/SB1]", OPEN, CLOSE, "仅本轮预测用户下句。"]
        .into_iter()
        .filter_map(|marker| cleaned.find(marker))
        .min()
    {
        cleaned.truncate(cleaned[..end].trim_end().len());
    }
    cleaned
}

pub(crate) fn clean_stderr(lines: &[String]) -> String {
    clean_diagnostic(&lines.join("\n")).replace('\n', " ; ")
}

fn parse_candidates(json: &str) -> Vec<String> {
    const GENERIC: &[&str] = &[
        "好",
        "行",
        "没问题",
        "继续做",
        "接着做吧",
        "好的继续",
        "还有吗",
        "继续",
        "好的",
        "可以",
        "继续吧",
        "继续实现",
        "继续优化",
        "继续执行",
        "继续实现这个方案",
        "按这个方案执行",
        "帮我完善一下",
        "还有别的吗",
        "我已授权",
        "我已确认",
        "已经完成",
    ];
    let Ok(values) = serde_json::from_str::<Vec<String>>(json) else {
        return Vec::new();
    };
    let mut accepted = Vec::new();
    for raw in values {
        let text = raw.trim();
        let key: String = text
            .chars()
            .filter(|c| {
                !c.is_whitespace() && !c.is_ascii_punctuation() && !"，。！？、：；…～".contains(*c)
            })
            .collect();
        if key.is_empty()
            || raw.chars().count() > 40
            || raw
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
            || text.contains(OPEN)
            || text.contains(CLOSE)
            || GENERIC.contains(&key.as_str())
            || accepted.iter().any(|s| s == text)
        {
            continue;
        }
        accepted.push(text.to_owned());
        if accepted.len() == 3 {
            break;
        }
    }
    accepted
}

#[derive(Clone, Default)]
enum State {
    Body,
    #[default]
    Probe,
    Hidden,
    AfterFrame,
}

#[derive(Clone, Default)]
pub struct PredictionFilter {
    state: State,
    utf8: Vec<u8>,
    newline: &'static str,
    cr: bool,
    fence: Option<(char, usize)>,
    fence_line: String,
    probe: String,
    payload: String,
    invalid: bool,
    quoted: bool,
    escaped: bool,
    close_len: usize,
    has_body: bool,
}

#[derive(Default)]
pub struct FilterResult {
    pub visible_text: String,
    pub candidates: Vec<String>,
}

impl PredictionFilter {
    pub fn tail_pending(&self) -> bool {
        matches!(self.state, State::Hidden | State::AfterFrame)
    }
    pub(crate) fn has_unfinished_frame(&self) -> bool {
        matches!(self.state, State::Hidden)
            || (matches!(self.state, State::Probe) && !self.probe.is_empty())
    }

    pub(crate) fn has_partial_close(&self) -> bool {
        self.close_len > 0
    }

    /// A detached probe may belong to an earlier ACP request. On mismatch let
    /// the caller route the new delta independently, without flushing the probe.
    pub(crate) fn push_continuation(&mut self, delta: &str) -> Option<String> {
        if matches!(self.state, State::Probe) {
            let mut trial = self.clone();
            for (i, c) in delta.char_indices() {
                if !trial.push(&delta[i..i + c.len_utf8()]).is_empty() {
                    return None;
                }
                if trial.tail_pending() {
                    break;
                }
            }
        }
        Some(self.push(delta))
    }

    /// Byte-oriented adapters may split a UTF-8 scalar. Never decode an incomplete
    /// sentinel as a replacement character, or flush it at EOF.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> String {
        let mut bytes = std::mem::take(&mut self.utf8);
        bytes.extend_from_slice(chunk);
        match std::str::from_utf8(&bytes) {
            Ok(s) => self.push(s),
            Err(e) => {
                let (prefix, rest) = bytes.split_at(e.valid_up_to());
                if e.error_len().is_none() {
                    self.utf8.extend_from_slice(rest);
                }
                self.push(std::str::from_utf8(prefix).unwrap_or_default())
            }
        }
    }

    pub fn push(&mut self, delta: &str) -> String {
        let mut out = String::new();
        for c in delta.chars() {
            if self.cr {
                self.cr = false;
                if c == '\n' {
                    self.consume('\n', "\r\n", &mut out);
                    continue;
                }
                self.consume('\r', "", &mut out);
            }
            if c == '\r' {
                self.cr = true;
            } else {
                self.consume(c, "\n", &mut out);
            }
        }
        self.has_body |= !out.trim().is_empty();
        out
    }

    fn consume(&mut self, c: char, eol: &'static str, out: &mut String) {
        // Only an incomplete header ends at a newline. Once the full header
        // matched, even a leading line break belongs to the invalid hidden payload.
        if c == '\n' && matches!(self.state, State::Probe) && !self.probe.is_empty() {
            self.probe.clear();
            self.invalid = true;
            self.state = State::AfterFrame;
            return;
        }
        if matches!(self.state, State::Hidden) {
            // Keep scanning for the terminator even after a malformed or oversized payload.
            if matches!(c, '\n' | '\r') {
                self.invalid = true;
            }
            if !self.invalid {
                if self.payload.len() + c.len_utf8() <= MAX_BYTES + CLOSE.len() {
                    self.payload.push(c);
                } else {
                    self.invalid = true;
                }
            }
            // An embedded closing marker inside a JSON string is data. Never
            // release the rest of the array, even when the payload is too long.
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if c == '\\' {
                    self.escaped = true;
                } else if c == '"' {
                    self.quoted = false;
                }
                return;
            }
            if c == '"' {
                self.quoted = true;
            }
            if CLOSE[self.close_len..].starts_with(c) {
                self.close_len += c.len_utf8();
                if self.close_len == CLOSE.len() {
                    self.state = State::AfterFrame;
                    self.close_len = 0;
                }
            } else {
                self.close_len = if c == '⟦' { c.len_utf8() } else { 0 };
            }
            return;
        }
        if matches!(self.state, State::AfterFrame) {
            if c.is_whitespace() {
                if c == '\n' {
                    self.newline = eol;
                }
                return;
            }
            self.payload.clear();
            self.probe.clear();
            self.invalid = false;
            self.state = State::Probe;
        }
        if matches!(self.state, State::Probe) && self.fence.is_none() && c != '\n' {
            self.probe.push(c);
            if OPEN.starts_with(&self.probe) {
                return;
            }
            if let Some(rest) = self.probe.strip_prefix(OPEN) {
                if rest.len() <= 16 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return;
                }
                if rest.strip_suffix('⟧').is_some_and(valid_nonce) {
                    self.state = State::Hidden;
                    return;
                }
            }
            self.probe.pop();
        }
        out.push_str(self.newline);
        self.newline = "";
        out.push_str(&self.probe);
        self.probe.clear();
        if c == '\n' {
            if let Some((ch, len)) = self.fence {
                if is_fence_close(&self.fence_line, ch, len) {
                    self.fence = None;
                }
            } else if let Some((ch, len, _)) = parse_fence_open(&self.fence_line) {
                self.fence = Some((ch, len));
            }
            self.fence_line.clear();
            self.newline = eol;
            self.state = State::Probe;
        } else {
            if !self.fence_line.is_empty()
                || (matches!(self.state, State::Probe) && matches!(c, ' ' | '`' | '~'))
            {
                self.fence_line.push(c);
            }
            self.state = State::Body;
            out.push(c);
        }
    }

    /// Return only the unconsumed visible suffix. An unfinished probe or hidden
    /// frame is never flushed, including on stop/disconnect.
    pub fn finish(self, expected_nonce: Option<&str>) -> FilterResult {
        let mut result = FilterResult::default();
        if matches!(self.state, State::AfterFrame)
            && self.has_body
            && self.utf8.is_empty()
            && !self.invalid
            && let Some(nonce) = expected_nonce
            && self
                .probe
                .strip_prefix(OPEN)
                .and_then(|s| s.strip_suffix('⟧'))
                == Some(nonce)
            && let Some(payload) = self.payload.strip_suffix(CLOSE)
            && payload.as_bytes().len() <= MAX_BYTES
        {
            result.candidates = parse_candidates(payload);
        } else if !self.tail_pending() && self.probe.is_empty() {
            result.visible_text.push_str(self.newline);
            if self.cr {
                result.visible_text.push('\r');
            }
        }
        result
    }
}

pub fn sanitize_complete(text: &str, expected_nonce: Option<&str>) -> FilterResult {
    if !text.contains('⟦') {
        return FilterResult {
            visible_text: text.to_owned(),
            candidates: Vec::new(),
        };
    }
    let mut filter = PredictionFilter::default();
    let mut visible_text = filter.push(text);
    let mut result = filter.finish(expected_nonce);
    visible_text.push_str(&result.visible_text);
    result.visible_text = visible_text;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ThreadCreationOrigin::*;

    const NONCE: &str = "17d4f30ac8ab0123";
    const FRAME: &str = "⟦SB1:17d4f30ac8ab0123⟧[\"看看边界\",\"测过没？\"]⟦/SB1⟧";

    #[test]
    fn no_frame_bytes_escape_at_any_utf8_split() {
        let input = format!("正文\r\n{FRAME}\r\n");
        for cut in 0..=input.len() {
            let mut filter = PredictionFilter::default();
            let (first, second) = input.as_bytes().split_at(cut);
            let mut body = filter.push_bytes(first);
            assert!("正文".starts_with(&body));
            body.push_str(&filter.push_bytes(second));
            assert_eq!(body, "正文");
            assert!(filter.tail_pending());
            let result = filter.finish(Some(NONCE));
            assert_eq!(result.visible_text, "");
            assert_eq!(result.candidates, ["看看边界", "测过没？"]);
        }
        let mut filter = PredictionFilter::default();
        assert_eq!(filter.push("正文\n"), "正文");
        for b in FRAME.as_bytes() {
            assert!(filter.push_bytes(&[*b]).is_empty());
        }
        assert_eq!(filter.finish(Some(NONCE)).candidates.len(), 2);
    }

    #[test]
    fn fences_inline_literals_and_false_prefixes_survive() {
        for fence in ["````", "  ~~~"] {
            let body = format!("{fence}rust\n{FRAME}\n{fence}\n示例 {FRAME}\n⟦SB1:example⟧\n");
            let mut filter = PredictionFilter::default();
            let mut out = String::new();
            for ch in body.chars() {
                out.push_str(&filter.push(&ch.to_string()));
            }
            out.push_str(&filter.finish(None).visible_text);
            assert_eq!(out, body);
            let result = sanitize_complete(&format!("{body}\n{FRAME}"), Some(NONCE));
            assert_eq!(result.visible_text, body);
            assert_eq!(result.candidates.len(), 2);
        }
    }

    #[test]
    fn diagnostic_wire_echo_and_stderr_are_cleaned_before_joining() {
        let wire = format!("RPC: 问题{} (code 1)", build_prediction_instruction(NONCE));
        assert_eq!(clean_diagnostic(&wire), "RPC: 问题");
        let escaped = serde_json::to_string(&wire).unwrap();
        assert!(!clean_diagnostic(&escaped).contains("SB1"));
        assert_eq!(
            clean_stderr(&["first".into(), "last".into(), FRAME.into()]),
            "first ; last"
        );
        assert_eq!(clean_stderr(&["first".into(), "⟦SB1:17".into()]), "first");
        assert_eq!(
            clean_stderr(&["first".into(), FRAME.into(), "last".into()]),
            "first ; last"
        );
    }

    #[test]
    fn truncated_header_before_lf_or_crlf_never_reaches_body() {
        let header = format!("{OPEN}{NONCE}⟧");
        for cut in header.char_indices().skip(1).map(|(i, _)| i) {
            for eol in ["\n", "\r\n"] {
                for rest in ["", "后续正文"] {
                    let raw = format!("正文{eol}{}{eol}{rest}", &header[..cut]);
                    let expected = if rest.is_empty() {
                        "正文".to_string()
                    } else {
                        format!("正文{eol}{rest}")
                    };
                    let mut filter = PredictionFilter::default();
                    let mut streamed = String::new();
                    for ch in raw.chars() {
                        streamed.push_str(&filter.push(&ch.to_string()));
                        assert!(
                            expected.starts_with(&streamed),
                            "{raw:?} leaked {streamed:?}"
                        );
                    }
                    assert_eq!(streamed, expected);
                    assert!(filter.finish(Some(NONCE)).candidates.is_empty());
                    assert_eq!(sanitize_complete(&raw, Some(NONCE)).visible_text, expected);
                }
            }
        }
        for literal in ["讨论 ⟦SB1:123\n", "⟦SB1:xyz\n", "~~~\n⟦SB\n~~~\n"] {
            assert_eq!(sanitize_complete(literal, None).visible_text, literal);
        }
    }

    #[test]
    fn newline_after_complete_header_hides_payload_until_close_or_eof() {
        for eol in ["\n", "\r\n"] {
            for tail in [
                r#"["查看详细日志"]⟦/SB1⟧"#,
                r#"["查看详细日志"]"#,
                "尚未闭合",
            ] {
                let raw = format!("正文{eol}{OPEN}{NONCE}⟧{eol}{tail}");
                let mut stream = PredictionFilter::default();
                let mut visible = String::new();
                for byte in raw.as_bytes() {
                    visible.push_str(&stream.push_bytes(std::slice::from_ref(byte)));
                    assert!("正文".starts_with(&visible));
                }
                let finished = stream.finish(Some(NONCE));
                assert!(finished.candidates.is_empty());
                assert_eq!(visible + &finished.visible_text, "正文");
                let clean = sanitize_complete(&raw, Some(NONCE));
                assert_eq!(clean.visible_text, "正文");
                assert!(clean.candidates.is_empty());
                assert_eq!(clean_diagnostic(&raw), "正文");
            }
        }
    }

    #[test]
    fn truncated_instruction_matches_only_a_real_template_prefix() {
        let suffix = build_prediction_instruction(NONCE);
        for normalized in [suffix.clone(), suffix.replace('\n', "\r\n")] {
            for (cut, _) in normalized.char_indices() {
                let fragment = &normalized[..cut];
                if fragment.contains("[SB1]") {
                    let prompt = format!("原始问题{fragment}");
                    assert_eq!(
                        truncated_instruction_body(&prompt),
                        Some("原始问题"),
                        "{prompt:?}"
                    );
                    assert_eq!(strip_prediction_instruction(&prompt), prompt);
                }
            }
        }
        assert!(truncated_instruction_body("讨论\n\n[SB1]\n仅本轮预测用户的成本").is_none());
    }

    #[test]
    fn generic_punctuation_variants_do_not_displace_specific_suggestions() {
        assert_eq!(
            candidates(
                r#"["好", "行。", "没问题！", "继续做", "接着做吧", "好的，继续", "好的, 继续!", "还有吗？", "继续，补上回归"]"#
            ),
            ["继续，补上回归"]
        );
    }

    #[test]
    fn truncation_never_flushes_a_probe_or_hidden_payload() {
        for (i, _) in FRAME.char_indices().skip(1) {
            for ending in ["", "\n", "\r\n"] {
                let text = format!("已输出\n{}{ending}", &FRAME[..i]);
                let result = sanitize_complete(&text, Some(NONCE));
                assert_eq!(result.visible_text, "已输出");
                assert!(result.candidates.is_empty());
                let mut stream = PredictionFilter::default();
                let mut visible = String::new();
                for byte in text.as_bytes() {
                    visible.push_str(&stream.push_bytes(std::slice::from_ref(byte)));
                    assert!("已输出".starts_with(&visible));
                }
                visible.push_str(&stream.finish(Some(NONCE)).visible_text);
                assert_eq!(visible, "已输出");
            }
        }
    }

    #[test]
    fn stale_disabled_and_bodyless_frames_are_hidden_without_acceptance() {
        for nonce in [None, Some("ffffffffffffffff")] {
            let result = sanitize_complete(&format!("答复\n{FRAME}"), nonce);
            assert_eq!(result.visible_text, "答复");
            assert!(result.candidates.is_empty());
        }
        for text in [FRAME.to_owned(), format!(" \n{FRAME}")] {
            let result = sanitize_complete(&text, Some(NONCE));
            assert!(result.visible_text.trim().is_empty());
            assert!(result.candidates.is_empty());
        }
    }

    #[test]
    fn later_body_invalidates_the_tail_and_resumes_streaming() {
        let mut filter = PredictionFilter::default();
        assert_eq!(filter.push(&format!("答复\n{FRAME}")), "答复");
        assert!(filter.tail_pending());
        assert_eq!(filter.push("\n还有正文"), "\n还有正文");
        assert!(!filter.tail_pending());
        assert!(filter.finish(Some(NONCE)).candidates.is_empty());
    }

    fn candidates(payload: &str) -> Vec<String> {
        let input = format!("答复\n⟦SB1:{NONCE}⟧{payload}⟦/SB1⟧");
        let result = sanitize_complete(&input, Some(NONCE));
        assert_eq!(result.visible_text, "答复");
        result.candidates
    }

    #[test]
    fn validates_unicode_count_controls_quality_and_priority() {
        let limit = "字".repeat(40);
        let payload = serde_json::json!([
            "",
            " ",
            "a\nb",
            "a\rb",
            "a\tb",
            "\u{7f}",
            "继续！",
            "⟦SB1:模仿",
            format!("{limit}字"),
            limit,
            "先看日志",
            "先看日志",
            "继续，补上回归",
            "第四条"
        ]);
        assert_eq!(
            candidates(&payload.to_string()),
            [limit, "先看日志".into(), "继续，补上回归".into()]
        );
        assert!(candidates("[]").is_empty());
        assert!(candidates("[1]").is_empty());
        assert_eq!(candidates(r#"["⟦/SB1⟧","看具体结果"]"#), ["看具体结果"]);
        assert!(candidates("[\"多行\",\n\"不合规\"]").is_empty());
        assert!(candidates("invalid").is_empty());
    }

    #[test]
    fn payload_limit_is_bytes_and_overflow_does_not_leak() {
        let mut payload = r#"["问下进展"]"#.to_string();
        payload.push_str(&" ".repeat(1024 - payload.len()));
        assert_eq!(candidates(&payload), ["问下进展"]);
        payload.push(' ');
        assert!(candidates(&payload).is_empty());
        assert!(candidates(&"长".repeat(10000)).is_empty());
    }

    #[test]
    fn instruction_roundtrip_preserves_the_exact_display_prompt() {
        let prompt = "原始问题\n\n[SB1]\n  ";
        let req = PredictionRequest::new("u", 42).unwrap();
        assert!(valid_nonce(&req.nonce));
        let wire = req.wire_prompt(prompt);
        assert!(wire.contains(&format!("⟦SB1:{}⟧[\"…\",\"…\"]⟦/SB1⟧", req.nonce)));
        assert_eq!(strip_prediction_instruction(&wire), prompt);
        let windows = req.wire_prompt("原始问题").replace('\n', "\r\n");
        assert_eq!(strip_prediction_instruction(&windows), "原始问题");
        assert_eq!(strip_prediction_instruction(prompt), prompt);
        assert_eq!(
            strip_prediction_instruction(&format!("示例\n{FRAME}")),
            format!("示例\n{FRAME}")
        );
    }

    #[test]
    fn requires_explicit_request_and_verified_top_level_human_turn() {
        let root = ThreadLineage::default();
        for origin in [
            UserLocal,
            UserFork,
            UserPeer,
            Delegated,
            ScheduledOnce,
            ScheduledRepeat,
            Automation,
            Imported,
            Unknown,
        ] {
            let meta = ThreadCreationMeta::from_origin(origin);
            assert_eq!(
                eligible(true, &meta, &root, false, false, "问题"),
                matches!(origin, UserLocal | UserFork | UserPeer)
            );
        }
        let mut meta = ThreadCreationMeta::from_origin(UserLocal);
        assert!(!eligible(false, &meta, &root, false, false, "问题"));
        assert!(!eligible(true, &meta, &root, true, false, "问题"));
        assert!(!eligible(true, &meta, &root, false, true, "steer"));
        assert!(!eligible(true, &meta, &root, false, false, " /compact"));
        assert!(!eligible(true, &meta, &root, false, false, "/help"));
        assert!(!eligible(
            true,
            &meta,
            &root,
            false,
            false,
            "/compact 保留测试"
        ));
        assert!(eligible(
            true,
            &meta,
            &root,
            false,
            false,
            "/tmp/log 里有什么？"
        ));
        let mut child = root.clone();
        child.parent_thread_id = Some("p".into());
        assert!(!eligible(true, &meta, &child, false, false, "问题"));
        child.parent_thread_id = None;
        child.delegation_request_id = Some("d".into());
        assert!(!eligible(true, &meta, &child, false, false, "问题"));
        meta.automation_id = Some("a".into());
        assert!(!eligible(true, &meta, &root, false, false, "问题"));
        meta.automation_id = None;
        meta.automation_run_id = Some("r".into());
        assert!(!eligible(true, &meta, &root, false, false, "问题"));
    }

    #[test]
    fn wo166_transcript_slice_and_clean_suggestion_match_dsh_predict_rules() {
        use super::super::cards::{ToolCallRecord, ToolPayload, ToolStatus};
        use crate::theme::ToolCategory;

        // 1. 70% head + 25% tail clipping preserves UTF-8 boundaries and caps at <= 600 chars.
        let long_cn = format!("{}{}{}", "甲".repeat(450), "中".repeat(200), "尾".repeat(200));
        let clipped = clip_prediction_message(&long_cn, DEFAULT_PREDICTION_MAX_MESSAGE_CHARS);
        assert!(clipped.chars().count() <= DEFAULT_PREDICTION_MAX_MESSAGE_CHARS);
        assert!(clipped.starts_with(&"甲".repeat(420)));
        assert!(clipped.contains(" … "));
        assert!(clipped.ends_with(&"尾".repeat(150)));
        assert_eq!(
            clip_prediction_message("短消息", DEFAULT_PREDICTION_MAX_MESSAGE_CHARS),
            "短消息"
        );

        // 2. Build transcript slices to tail 8 messages, skips system wake messages, cleans legacy
        //    [SB1] markers, attaches deduplicated tool names, and prepends cwd.
        let mut items = Vec::new();
        for i in 1..=6 {
            items.push(TranscriptItem::user(
                format!("u-{i}"),
                format!("第 {i} 轮问题"),
                "t",
            ));
            items.push(TranscriptItem::assistant(
                format!("a-{i}"),
                format!("第 {i} 轮回复"),
                "t",
                false,
            ));
        }
        items.push(TranscriptItem::user(
            "u-wake",
            "[workbench thread watch] wake",
            "t-wake",
        ));
        items.push(TranscriptItem::user(
            "u-7",
            format!("请检查构建{}", build_prediction_instruction(NONCE)),
            "t",
        ));
        items.push(TranscriptItem::ToolCall(ToolCallRecord {
            id: "tc-1".into(),
            category: ToolCategory::Read,
            tool_name: "read_file".into(),
            summary: "read Cargo.toml".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Text { detail: "ok".into() },
            expanded: false,
        }));
        items.push(TranscriptItem::ToolCall(ToolCallRecord {
            id: "tc-2".into(),
            category: ToolCategory::Read,
            tool_name: "read_file".into(),
            summary: "read again".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Text { detail: "ok".into() },
            expanded: false,
        }));
        items.push(TranscriptItem::ToolCall(ToolCallRecord {
            id: "tc-3".into(),
            category: ToolCategory::Exec,
            tool_name: "run_command".into(),
            summary: "cargo test".into(),
            status: ToolStatus::Succeeded,
            line_count: None,
            duration_ms: None,
            payload: ToolPayload::Text { detail: "ok".into() },
            expanded: false,
        }));
        items.push(TranscriptItem::assistant(
            "a-7",
            format!("构建日志已分析完毕\n{FRAME}"),
            "t",
            false,
        ));

        let transcript = build_prediction_transcript(
            &items,
            Some(r"C:\repo\pocket4d"),
            DEFAULT_PREDICTION_MAX_CONTEXT_MESSAGES,
            DEFAULT_PREDICTION_MAX_MESSAGE_CHARS,
        );
        assert!(transcript.starts_with("工作目录：C:\\repo\\pocket4d\n\n对话尾部：\n"));
        assert!(!transcript.contains("第 1 轮问题"), "tail 8 must drop oldest turns");
        assert!(!transcript.contains("第 3 轮问题"), "tail 8 must drop oldest turns");
        assert!(transcript.contains("用户: 第 4 轮问题"));
        assert!(transcript.contains("用户: 请检查构建"));
        assert!(transcript.contains("助手: 构建日志已分析完毕（调用工具：read_file、run_command）"));
        assert!(!transcript.contains("SB1"), "legacy SB1 markers must be stripped");
        assert!(!transcript.contains("workbench thread watch"));

        // 3. System prompt embeds suggestion char limit and no-placeholder rules.
        let sys = build_prediction_system_prompt(DEFAULT_PREDICTION_MAX_SUGGESTION_CHARS);
        assert!(sys.contains("不超过 32 个汉字或 32 个英文单词"));
        assert!(sys.contains("不要输出 NONE、无、N/A 之类的占位字样"));

        // 4. clean_prediction_suggestion handles Chinese/English stripping and rejects NONE/N/A/无.
        assert_eq!(
            clean_prediction_suggestion("  \n1. \"运行 wo166 回归测试。\"\n多余解释", 32).as_deref(),
            Some("运行 wo166 回归测试")
        );
        assert_eq!(
            clean_prediction_suggestion("- `Run unit tests for auth module.`", 32).as_deref(),
            Some("Run unit tests for auth module")
        );
        assert_eq!(
            clean_prediction_suggestion("2）「检查 src/lib.rs 报错」", 32).as_deref(),
            Some("检查 src/lib.rs 报错")
        );
        assert_eq!(
            clean_prediction_suggestion("cd ..", 32).as_deref(),
            Some("cd ..")
        );
        for rejected in [
            "",
            "   \n  ",
            "NONE",
            "none",
            "\"N/A\"",
            "- 无。",
            "没有",
            "无法预测",
            "什么都不输出",
            "不输出",
            "空回复",
            "空",
        ] {
            assert_eq!(
                clean_prediction_suggestion(rejected, 32),
                None,
                "placeholder {rejected:?} must be rejected"
            );
        }
    }
}
