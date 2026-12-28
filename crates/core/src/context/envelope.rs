//! Managed wire context envelope wrapping & stripping (`WO-160`).
//!
//! Managed context blocks (Agy first-turn bootstrap, dynamic pinned-fact recovery blocks,
//! handoff/relay bundles) are ONLY attached to wire payloads sent to engines — never stored in
//! SQLite `UserMessage.content` or FTS5.
//!
//! When reading back native session histories for fork (`command/fork.rs`), local session import
//! (`harness/local_sessions.rs`), or disconnect reconciliation, `strip_managed_context_envelope`
//! cleanly strips verified host-emitted envelopes while preserving user-typed literals that look
//! similar.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// Opening prefix for host-managed wire context envelopes.
pub const MANAGED_ENVELOPE_OPEN_PREFIX: &str = "[Pocket4D:ctx ";
/// Closing marker for host-managed wire context envelopes.
pub const MANAGED_ENVELOPE_CLOSE: &str = "[/Pocket4D:ctx]";
/// Escaped representation used inside managed body if it ever contains the closing marker.
const ESCAPED_ENVELOPE_CLOSE: &str = "[\\/Pocket4D:ctx]";

/// Metadata stamped onto a wire envelope header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvelopeMeta {
    pub version: i64,
    pub receipt_id: String,
    pub channel: String,
}

/// Result of attempting to strip a leading managed context envelope from native history text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripEnvelopeResult {
    pub clean_text: String,
    pub stripped_receipt_id: Option<String>,
    pub stripped_legacy_worktree: bool,
}

/// Wraps `managed_body` ahead of `user_body` inside a verifiable `[Pocket4D:ctx ...]` wire envelope.
///
/// If `managed_body` is blank, returns `user_body` unchanged.
pub fn wrap_wire_user_prompt(
    meta: &EnvelopeMeta,
    managed_body: &str,
    user_body: &str,
) -> String {
    let trimmed_body = managed_body.trim();
    if trimmed_body.is_empty() {
        return user_body.to_string();
    }
    let safe_receipt: String = meta
        .receipt_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let safe_channel: String = meta
        .channel
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let escaped_managed = trimmed_body.replace(MANAGED_ENVELOPE_CLOSE, ESCAPED_ENVELOPE_CLOSE);
    let header = format!(
        "{MANAGED_ENVELOPE_OPEN_PREFIX}v={} receipt={} kind={}]",
        meta.version, safe_receipt, safe_channel
    );
    if user_body.is_empty() {
        format!("{header}\n{escaped_managed}\n{MANAGED_ENVELOPE_CLOSE}")
    } else {
        format!("{header}\n{escaped_managed}\n{MANAGED_ENVELOPE_CLOSE}\n\n{user_body}")
    }
}

fn parse_header_receipt_id(header_line: &str) -> Option<(String, String)> {
    let inner = header_line
        .strip_prefix(MANAGED_ENVELOPE_OPEN_PREFIX)?
        .strip_suffix(']')?;
    let mut has_version = false;
    let mut receipt_id: Option<String> = None;
    let mut channel: Option<String> = None;
    for part in inner.split_ascii_whitespace() {
        if let Some(v) = part.strip_prefix("v=")
            && v.parse::<i64>().is_ok()
        {
            has_version = true;
        } else if let Some(r) = part.strip_prefix("receipt=")
            && !r.is_empty()
        {
            receipt_id = Some(r.to_string());
        } else if let Some(k) = part.strip_prefix("kind=")
            && !k.is_empty()
        {
            channel = Some(k.to_string());
        }
    }
    if has_version {
        Some((receipt_id?, channel?))
    } else {
        None
    }
}

fn looks_like_host_receipt_id(receipt_id: &str) -> bool {
    (receipt_id.starts_with("fdr-")
        || receipt_id.starts_with("agyboot-")
        || receipt_id.starts_with("handoff-")
        || receipt_id.starts_with("relay-"))
        && receipt_id.len() >= 8
        && receipt_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Strips a leading Pocket4D managed context envelope (and legacy `[WORKTREE POLICY FORBID]`
/// prefix) from native engine history text.
///
/// Security / purity guarantee (`T-25`):
/// - When `known_receipt_ids` is `Some(known)`, a `[Pocket4D:ctx ...]` envelope is stripped
///   **ONLY** when its `receipt=<id>` is present in `known`. Any user-authored text starting with
///   a lookalike `[Pocket4D:ctx ...]` header is preserved verbatim!
/// - When `known_receipt_ids` is `None` (e.g. importing an external native session file whose
///   receipts are not in this DB), strips only well-formed envelopes whose receipt ID matches
///   Pocket4D's host receipt prefix (`fdr-` / `agyboot-` / `handoff-` / `relay-`).
pub fn strip_managed_context_envelope(
    raw: &str,
    known_receipt_ids: Option<&HashSet<String>>,
) -> StripEnvelopeResult {
    let mut current = raw;
    let mut stripped_receipt_id: Option<String> = None;
    let mut stripped_legacy_worktree = false;

    // 1. Check structured `[Pocket4D:ctx v=... receipt=... kind=...]` envelope.
    let trimmed_start = current.trim_start_matches('\u{feff}');
    if trimmed_start.starts_with(MANAGED_ENVELOPE_OPEN_PREFIX)
        && let Some(first_nl) = trimmed_start.find('\n')
    {
        let header_line = trimmed_start[..first_nl].trim_end_matches('\r');
        if let Some((receipt_id, _channel)) = parse_header_receipt_id(header_line) {
            let authorized = match known_receipt_ids {
                Some(known) => known.contains(&receipt_id),
                None => looks_like_host_receipt_id(&receipt_id),
            };
            if authorized
                && let Some(close_rel) = trimmed_start[first_nl + 1..].find(MANAGED_ENVELOPE_CLOSE)
            {
                let after_close_idx = first_nl + 1 + close_rel + MANAGED_ENVELOPE_CLOSE.len();
                let tail = &trimmed_start[after_close_idx..];
                // Strip the standard separator newlines immediately following the close marker.
                let cleaned_tail = tail
                    .strip_prefix("\r\n\r\n")
                    .or_else(|| tail.strip_prefix("\n\n"))
                    .or_else(|| tail.strip_prefix("\r\n"))
                    .or_else(|| tail.strip_prefix('\n'))
                    .unwrap_or(tail);
                current = cleaned_tail;
                stripped_receipt_id = Some(receipt_id);
            }
        }
    }

    // 2. Also strip historical pre-WO-160 `[WORKTREE POLICY FORBID]` prefix when importing or
    //    forking legacy sessions.
    let after_env_trim = current.trim_start();
    if after_env_trim.starts_with("[WORKTREE POLICY FORBID]")
        && let Some(split_idx) = after_env_trim.find("\n\n")
    {
        current = &after_env_trim[split_idx + 2..];
        stripped_legacy_worktree = true;
    }

    StripEnvelopeResult {
        clean_text: current.to_string(),
        stripped_receipt_id,
        stripped_legacy_worktree,
    }
}
