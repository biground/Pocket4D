//! Zero-IPC pre-published Pi context sidecar JSON & managed `.mjs` guard extension (`WO-160`).
//!
//! Safety ordering for active revocation / workspace deletion (`R3-P1-02`, `R4-P1-01`):
//! - Step 0 (BEFORE SQLite commit): atomically overwrite `<thread_id>.e<native_epoch>.json` with
//!   `{ schema_version: 2, invalidated: true, ... }` and `sync_all()`. If Step 0 fails while a Pi
//!   subprocess is live, the caller MUST stop/reclaim that Pi subprocess before finishing revocation
//!   so the independent process can never project revoked facts from a stale sidecar.
//! - Step 1 (INSIDE SQLite IMMEDIATE tx): commit fact/profile mutation and set
//!   `thread_context_states.sidecar_synced_digest = NULL`.
//! - Step 2 (AFTER SQLite commit): write the fresh `invalidated: false` snapshot (after secret scan)
//!   and persist `sidecar_synced_{epoch,native_session_id,digest}`.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::context::secrets::{SecretSurface, ensure_no_managed_secret};

/// Schema version embedded in Pi sidecar JSON files (`v2` supports `invalidated` + `branch_leaf_hint`).
pub const PI_SIDECAR_SCHEMA_VERSION: u32 = 2;

/// Filename of the managed Pi guard extension materialized under `<data_dir>/pi-extensions/`.
pub const MANAGED_PI_GUARD_FILENAME: &str = "p4d-context-guard.mjs";

/// Environment variable passing the pre-published sidecar path to the Pi extension.
pub const ENV_P4D_CONTEXT_SIDECAR_PATH: &str = "P4D_CONTEXT_SIDECAR_PATH";
/// Environment variable binding the Pi extension to a single logical `thread_id`.
pub const ENV_P4D_CONTEXT_THREAD_ID: &str = "P4D_CONTEXT_THREAD_ID";
/// Environment variable binding the Pi extension to a single monotonic `native_epoch`.
pub const ENV_P4D_CONTEXT_NATIVE_EPOCH: &str = "P4D_CONTEXT_NATIVE_EPOCH";

/// Sidecar JSON payload read synchronously by `p4d-context-guard.mjs` during `context` events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiContextSidecarPayload {
    pub schema_version: u32,
    pub invalidated: bool,
    pub thread_id: String,
    pub project_id: String,
    pub native_epoch: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_leaf_hint: Option<String>,
    pub thread_facts_revision: i64,
    pub project_facts_revision: i64,
    pub project_profile_revision: i64,
    pub effective_digest: String,
    pub revoked_all: bool,
    pub recovery_block: String,
    pub updated_at_ms: i64,
}

impl PiContextSidecarPayload {
    /// Builds an explicit invalidation marker written BEFORE SQLite revocation commits (`Step 0`).
    pub fn invalidated_marker(
        thread_id: impl Into<String>,
        project_id: impl Into<String>,
        native_epoch: i64,
        updated_at_ms: i64,
    ) -> Self {
        Self {
            schema_version: PI_SIDECAR_SCHEMA_VERSION,
            invalidated: true,
            thread_id: thread_id.into(),
            project_id: project_id.into(),
            native_epoch,
            native_session_id: None,
            branch_leaf_hint: None,
            thread_facts_revision: 0,
            project_facts_revision: 0,
            project_profile_revision: 0,
            effective_digest: String::new(),
            revoked_all: true,
            recovery_block: String::new(),
            updated_at_ms,
        }
    }
}

fn sanitize_id_for_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(96));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 96 {
            break;
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

/// Directory storing per-`(thread_id, native_epoch)` Pi context sidecar JSON files.
pub fn sidecar_dir_for(data_dir: &Path) -> PathBuf {
    data_dir.join("pi-context-sidecars")
}

/// Deterministic sidecar file path `<data_dir>/pi-context-sidecars/<thread_id>.e<native_epoch>.json`.
pub fn sidecar_path_for(data_dir: &Path, thread_id: &str, native_epoch: i64) -> PathBuf {
    let safe_tid = sanitize_id_for_filename(thread_id);
    sidecar_dir_for(data_dir).join(format!("{safe_tid}.e{native_epoch}.json"))
}

/// Step 0 of active revocation / project deletion: atomically overwrites the active sidecar with
/// `{ schema_version: 2, invalidated: true }` and `sync_all()` BEFORE committing the SQLite tx.
pub fn invalidate_pi_sidecar_before_tx(
    data_dir: &Path,
    thread_id: &str,
    project_id: &str,
    native_epoch: i64,
    now_ms: i64,
) -> std::io::Result<PathBuf> {
    let path = sidecar_path_for(data_dir, thread_id, native_epoch);
    let marker = PiContextSidecarPayload::invalidated_marker(
        thread_id,
        project_id,
        native_epoch,
        now_ms,
    );
    let encoded = serde_json::to_vec(&marker)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    atomic_write_synced(&path, &encoded)?;
    Ok(path)
}

/// Step 2 after SQLite commit: secret-scans and atomically publishes the fresh Pi sidecar JSON.
pub fn publish_pi_sidecar_after_tx(
    data_dir: &Path,
    payload: &PiContextSidecarPayload,
) -> Result<PathBuf, String> {
    let encoded_str = serde_json::to_string_pretty(payload)
        .map_err(|err| format!("serialize pi sidecar JSON: {err}"))?;
    ensure_no_managed_secret(&encoded_str, SecretSurface::PiSidecar)
        .map_err(|err| err.to_string())?;
    let path = sidecar_path_for(data_dir, &payload.thread_id, payload.native_epoch);
    atomic_write_synced(&path, encoded_str.as_bytes())
        .map_err(|err| format!("write pi sidecar '{}': {err}", path.display()))?;
    Ok(path)
}

/// Reads and parses a Pi sidecar JSON file from disk if present and valid.
pub fn read_pi_sidecar(path: &Path) -> Option<PiContextSidecarPayload> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<PiContextSidecarPayload>(&raw).ok()
}

/// Removes all sidecar JSON files belonging to `thread_id` across all epochs.
pub fn remove_pi_sidecar_files_for_thread(data_dir: &Path, thread_id: &str) -> usize {
    let dir = sidecar_dir_for(data_dir);
    let prefix = format!("{}.e", sanitize_id_for_filename(thread_id));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(&prefix) && name_str.ends_with(".json") {
            if std::fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Materializes the managed zero-IPC `p4d-context-guard.mjs` Pi extension under
/// `<data_dir>/pi-extensions/p4d-context-guard.mjs` and returns its path.
pub fn ensure_managed_pi_guard_extension(data_dir: &Path) -> std::io::Result<PathBuf> {
    let dir = data_dir.join("pi-extensions");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(MANAGED_PI_GUARD_FILENAME);
    if let Ok(existing) = std::fs::read_to_string(&path)
        && existing == MANAGED_PI_GUARD_MJS
    {
        return Ok(path);
    }
    atomic_write_synced(&path, MANAGED_PI_GUARD_MJS.as_bytes())?;
    Ok(path)
}

fn atomic_write_synced(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = dest.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "destination has no parent")
    })?;
    std::fs::create_dir_all(parent)?;
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sidecar.json");
    let tmp = parent.join(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = std::fs::remove_file(dest);
            let res = std::fs::rename(&tmp, dest);
            if res.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            res
        }
    }
}

/// Real zero-IPC Node.js ESM extension loaded into Pi via `--extension <path>`.
///
/// Design invariants (`T-06`, `T-20`, `R3-P1-02`, `R4-P1-01`):
/// - Zero IPC back to Pocket4D; synchronously reads the pre-published sidecar JSON from
///   `P4D_CONTEXT_SIDECAR_PATH`.
/// - Strictly verifies `schema_version === 2`, `!invalidated`, `thread_id`, `native_epoch`,
///   `native_session_id` (when available), and active-branch ancestry for `branch_leaf_hint`
///   (allowing leaf advancement by newly appended compaction entries on the same branch!).
/// - Activates recovery projection after `auto_compaction_end` (including `willRetry: true`) or
///   `session_compact`, deduplicated per `(latestCompactionEntryId, effective_digest)`.
/// - Injects at a safe message boundary: NEVER splits an assistant `toolCall` from its following
///   `toolResult` messages, and NEVER alters the system prompt header or tool declarations.
pub const MANAGED_PI_GUARD_MJS: &str = r#"import fs from "node:fs";

const EXPECTED_SCHEMA_VERSION = 2;

function readSidecar(sidecarPath) {
  if (!sidecarPath || typeof sidecarPath !== "string") {
    return null;
  }
  try {
    const raw = fs.readFileSync(sidecarPath, "utf8");
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object") {
      return null;
    }
    return parsed;
  } catch {
    return null;
  }
}

function getSessionManager(ctx) {
  if (!ctx || typeof ctx !== "object") return null;
  return ctx.sessionManager || ctx.session || null;
}

function getCurrentSessionId(ctx) {
  const sm = getSessionManager(ctx);
  if (!sm) return null;
  if (typeof sm.getSessionId === "function") {
    const sid = sm.getSessionId();
    if (typeof sid === "string" && sid.trim()) return sid.trim();
  }
  if (typeof sm.sessionId === "string" && sm.sessionId.trim()) {
    return sm.sessionId.trim();
  }
  return null;
}

function getActiveBranchEntries(ctx) {
  const sm = getSessionManager(ctx);
  if (!sm) return null;
  if (typeof sm.getBranch === "function") {
    const branch = sm.getBranch();
    if (Array.isArray(branch)) return branch;
  }
  return null;
}

function getCurrentLeafId(ctx) {
  const sm = getSessionManager(ctx);
  if (!sm) return null;
  if (typeof sm.getLeafId === "function") {
    const leaf = sm.getLeafId();
    if (typeof leaf === "string" && leaf.trim()) return leaf.trim();
  }
  if (typeof sm.leafId === "string" && sm.leafId.trim()) {
    return sm.leafId.trim();
  }
  return null;
}

function isLeafHintCompatibleWithActiveBranch(branchLeafHint, ctx) {
  if (!branchLeafHint || typeof branchLeafHint !== "string" || !branchLeafHint.trim()) {
    return true;
  }
  const hint = branchLeafHint.trim();
  const branch = getActiveBranchEntries(ctx);
  if (Array.isArray(branch) && branch.length > 0) {
    // Active branch entries include ancestors through the current leaf; when Pi appends a
    // compaction entry, the leaf advances while keeping the pre-published hint on the branch.
    return branch.some((entry) => entry && typeof entry.id === "string" && entry.id === hint);
  }
  const leafId = getCurrentLeafId(ctx);
  if (!leafId) return true;
  return leafId === hint;
}

function findLatestCompactionEntryId(ctx, fallbackId) {
  const branch = getActiveBranchEntries(ctx);
  if (Array.isArray(branch)) {
    for (let i = branch.length - 1; i >= 0; i -= 1) {
      const entry = branch[i];
      if (entry && entry.type === "compaction" && typeof entry.id === "string" && entry.id) {
        return entry.id;
      }
    }
  }
  return fallbackId || null;
}

function messageHasToolCall(msg) {
  if (!msg || typeof msg !== "object") return false;
  if (msg.role !== "assistant") return false;
  if (Array.isArray(msg.toolCalls) && msg.toolCalls.length > 0) return true;
  if (Array.isArray(msg.content)) {
    return msg.content.some(
      (part) => part && typeof part === "object" && (part.type === "toolCall" || part.type === "tool_use")
    );
  }
  return false;
}

function isToolResultMessage(msg) {
  if (!msg || typeof msg !== "object") return false;
  if (msg.role === "toolResult" || msg.role === "tool") return true;
  if (Array.isArray(msg.content)) {
    return msg.content.some(
      (part) => part && typeof part === "object" && (part.type === "toolResult" || part.type === "tool_result")
    );
  }
  return false;
}

function findSafeInsertionIndex(messages) {
  if (!Array.isArray(messages) || messages.length === 0) {
    return 0;
  }
  // Never split an assistant toolCall from its matching trailing toolResult messages.
  let idx = messages.length;
  // Walk backward past any open assistant toolCall block without completed user boundary.
  while (idx > 0) {
    const prev = messages[idx - 1];
    if (messageHasToolCall(prev)) {
      // If the very last message is an assistant toolCall awaiting tool results, insert BEFORE it.
      idx -= 1;
      continue;
    }
    if (isToolResultMessage(prev)) {
      // Tool result messages are completed; safe to insert AFTER the last toolResult unless
      // another toolCall/toolResult pair is incomplete — here inserting at `idx` keeps the
      // preceding toolCall -> toolResult group 100% contiguous and unbroken.
      break;
    }
    break;
  }
  return idx;
}

function messageContainsDigestMarker(msg, digest) {
  if (!msg || typeof msg !== "object" || !digest) return false;
  const marker = `p4d_recovery_digest=${digest}`;
  if (typeof msg.content === "string") {
    return msg.content.includes(marker);
  }
  if (Array.isArray(msg.content)) {
    return msg.content.some(
      (part) => part && typeof part === "object" && typeof part.text === "string" && part.text.includes(marker)
    );
  }
  return false;
}

export function createP4dContextGuardState(env = process.env) {
  const sidecarPath = env.P4D_CONTEXT_SIDECAR_PATH || "";
  const expectedThreadId = (env.P4D_CONTEXT_THREAD_ID || "").trim();
  const expectedEpochRaw = Number(env.P4D_CONTEXT_NATIVE_EPOCH || "0");
  const expectedEpoch = Number.isFinite(expectedEpochRaw) ? expectedEpochRaw : 0;

  let pendingCompaction = false;
  let pendingCompactionId = null;
  let lastInjectedKey = null;

  function onCompactionEvent(event, ctx) {
    // Only project recovery on completed compaction (including auto-compaction with willRetry=true).
    if (event && event.aborted === true) {
      return;
    }
    if (event && typeof event.errorMessage === "string" && event.errorMessage.trim()) {
      return;
    }
    pendingCompaction = true;
    const entryId =
      (event && event.result && typeof event.result.id === "string" && event.result.id) ||
      (event && typeof event.entryId === "string" && event.entryId) ||
      findLatestCompactionEntryId(ctx, null) ||
      `compact-${Date.now()}`;
    pendingCompactionId = entryId;
  }

  function onContextEvent(event, ctx) {
    if (!event || !Array.isArray(event.messages)) {
      return undefined;
    }
    const latestCompactionId = findLatestCompactionEntryId(ctx, pendingCompactionId);
    if (!pendingCompaction && !latestCompactionId) {
      return undefined;
    }
    const payload = readSidecar(sidecarPath);
    if (!payload) {
      return undefined;
    }
    if (payload.schema_version !== EXPECTED_SCHEMA_VERSION) {
      return undefined;
    }
    if (payload.invalidated === true) {
      return undefined;
    }
    if (expectedThreadId && payload.thread_id !== expectedThreadId) {
      return undefined;
    }
    if (expectedEpoch > 0 && payload.native_epoch !== expectedEpoch) {
      return undefined;
    }
    const currentSid = getCurrentSessionId(ctx);
    if (
      currentSid &&
      typeof payload.native_session_id === "string" &&
      payload.native_session_id.trim() &&
      payload.native_session_id.trim() !== currentSid
    ) {
      return undefined;
    }
    if (!isLeafHintCompatibleWithActiveBranch(payload.branch_leaf_hint, ctx)) {
      return undefined;
    }
    const recoveryBlock = typeof payload.recovery_block === "string" ? payload.recovery_block.trim() : "";
    const digest = typeof payload.effective_digest === "string" ? payload.effective_digest.trim() : "";
    if (!recoveryBlock || !digest) {
      return undefined;
    }

    const dedupeKey = `${latestCompactionId || "none"}:${digest}`;
    if (lastInjectedKey === dedupeKey) {
      return undefined;
    }
    if (event.messages.some((m) => messageContainsDigestMarker(m, digest))) {
      lastInjectedKey = dedupeKey;
      pendingCompaction = false;
      return undefined;
    }

    const insertAt = findSafeInsertionIndex(event.messages);
    const recoveryMessage = {
      role: "user",
      content: [
        {
          type: "text",
          text: `[Pocket4D:pi-recovery p4d_recovery_digest=${digest}]\n${recoveryBlock}\n[/Pocket4D:pi-recovery]`,
        },
      ],
      timestamp: Date.now(),
    };
    const nextMessages = [
      ...event.messages.slice(0, insertAt),
      recoveryMessage,
      ...event.messages.slice(insertAt),
    ];
    lastInjectedKey = dedupeKey;
    pendingCompaction = false;
    return { messages: nextMessages };
  }

  return {
    onCompactionEvent,
    onContextEvent,
  };
}

export default function p4dContextGuard(pi) {
  const guard = createP4dContextGuardState(process.env);
  if (!pi || typeof pi.on !== "function") {
    return;
  }
  pi.on("session_compact", (event, ctx) => guard.onCompactionEvent(event, ctx));
  pi.on("auto_compaction_end", (event, ctx) => guard.onCompactionEvent(event, ctx));
  pi.on("context", (event, ctx) => guard.onContextEvent(event, ctx));
}
"#;
