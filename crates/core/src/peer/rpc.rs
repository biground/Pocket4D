//! Symmetric length-prefixed Peer RPC wire framing and typed method contracts (`M6-04`/`M6-05`).
//!
//! Runs directly over any authenticated `AsyncRead + AsyncWrite + Unpin` stream (M6 Tailscale
//! direct mTLS streams and M7 Relay WSS tunnel mTLS streams share the exact same framing layer).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::PeerError;
use crate::delegation::{DelegationPhase, DelegationRecord, compute_payload_hash};
use crate::model::{
    DraftAnnotation, FilePathAttachment, HarnessKind, ImageAttachment, InteractionResolution,
    PendingInteractionKind, PendingInteractionRef, SequencedTranscriptItem, ThinkingLevel,
    ThreadCreationOrigin, ThreadReference, ThreadRunState, ThreadSummary, TranscriptPage,
    TurnMetrics,
};
use crate::watch::WatchTerminalOutcome;

/// Hard upper bound for a single Peer RPC frame payload (4 MiB).
pub const MAX_PEER_RPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Unified response payload byte budget for thread index & top-level pending responses (3 MiB, `P1-04`).
pub const MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES: usize = 3 * 1024 * 1024;

pub const METHOD_LIST_SHARED_WORKSPACES: &str = "list_shared_workspaces";
pub const METHOD_GET_CAPABILITIES: &str = "get_capabilities";
pub const METHOD_LIST_THREADS: &str = "list_threads";
pub const METHOD_CREATE_THREAD: &str = "create_thread";
pub const METHOD_UPDATE_THREAD_CONFIG: &str = "update_thread_config";
pub const METHOD_READ_THREAD: &str = "read_thread";
pub const METHOD_DELEGATE_START: &str = "delegate_start";
pub const METHOD_DELEGATE_RECONCILE: &str = "delegate_reconcile";
pub const METHOD_DELEGATE_STATUS: &str = "delegate_status";
pub const METHOD_THREAD_SEND: &str = "thread_send";
pub const METHOD_THREAD_CANCEL: &str = "thread_cancel";
pub const METHOD_WATCH_REGISTER: &str = "watch_register";
pub const METHOD_WATCH_TERMINAL_CALLBACK: &str = "watch_terminal_callback";
pub const METHOD_SUBSCRIBE_THREAD_VIEW: &str = "subscribe_thread_view";
pub const METHOD_UNSUBSCRIBE_THREAD_VIEW: &str = "unsubscribe_thread_view";
pub const METHOD_THREAD_TRANSCRIPT_SNAPSHOT: &str = "thread_transcript_snapshot";
/// Read-only scoped workspace directory listing RPC (`WO-119C-2`).
pub const METHOD_LIST_DIR: &str = "list_dir";
/// Read-only bounded workspace file preview RPC (`WO-119C-2`).
pub const METHOD_READ_FILE: &str = "read_file";
/// Read-only confirmed thread change summary & diff preview RPC (`WO-119C-2`).
pub const METHOD_LIST_CHANGES: &str = "list_changes";
/// Authorized thread index RPC with `main` / `children` / `attention` / `all` views (`WO-142A`).
pub const METHOD_LIST_THREAD_INDEX: &str = "list_thread_index";
/// Authorized contiguous ancestor path lookup RPC (`WO-142A`).
pub const METHOD_GET_THREAD_PATH: &str = "get_thread_path";
/// Connection-scoped thread index invalidation subscription RPCs (`WO-142A`).
pub const METHOD_SUBSCRIBE_THREAD_INDEX: &str = "subscribe_thread_index";
pub const METHOD_UNSUBSCRIBE_THREAD_INDEX: &str = "unsubscribe_thread_index";
/// Offset-based chunked binary file read RPC (<= 192 KiB/chunk, <= 16 MiB total, `WO-142A`).
pub const METHOD_READ_FILE_BYTES: &str = "read_file_bytes";
/// Manual desktop UI-only Peer RPC method resolving a pending approval or question on a remote
/// shared-workspace thread (`V3-06`). NEVER exposed to Codex `dynamicTools` or `workbench-cli`.
pub const METHOD_RESOLVE_INTERACTION: &str = "resolve_interaction";
/// Renames a remote thread and locks its title (`WO-181`).
pub const METHOD_RENAME_THREAD: &str = "rename_thread";
/// Cascade-archives a remote thread and its recursive descendants (`WO-181`).
pub const METHOD_ARCHIVE_THREAD: &str = "archive_thread";
/// Restores an archived remote thread (and optionally its descendants) (`WO-181`).
pub const METHOD_UNARCHIVE_THREAD: &str = "unarchive_thread";
/// Syncs pinned state for a remote thread in host `app_preferences["pinned_threads"]` (`WO-181`).
pub const METHOD_SET_THREAD_PINNED: &str = "set_thread_pinned";
/// Forks a remote thread at tip or a specific message and returns the new thread summary (`WO-181`).
pub const METHOD_FORK_THREAD: &str = "fork_thread";
/// Lists remote scheduled tasks filtered strictly by authorized shared workspaces (`WO-181`).
pub const METHOD_LIST_SCHEDULED_TASKS: &str = "list_scheduled_tasks";
/// Triggers an immediate manual run of an authorized remote scheduled task (`WO-181`).
pub const METHOD_RUN_SCHEDULED_TASK: &str = "run_scheduled_task";
/// Enables or disables an authorized remote scheduled task (`WO-181`).
pub const METHOD_TOGGLE_SCHEDULED_TASK: &str = "toggle_scheduled_task";
/// Begins a chunked remote attachment upload (`image` <= 8 MiB, `file` <= 16 MiB, `WO-195`).
pub const METHOD_UPLOAD_ATTACHMENT_BEGIN: &str = "upload_attachment_begin";
/// Appends one bounded sequential chunk (<= 192 KiB raw) to an active remote upload (`WO-195`).
pub const METHOD_UPLOAD_ATTACHMENT_CHUNK: &str = "upload_attachment_chunk";
/// Verifies SHA-256 and atomically commits an uploaded image or general file (`WO-195`).
pub const METHOD_UPLOAD_ATTACHMENT_COMMIT: &str = "upload_attachment_commit";
/// Lists pending context retention proposals for an authorized remote thread (`WO-207`).
pub const METHOD_LIST_CONTEXT_PROPOSALS: &str = "list_context_proposals";
/// Resolves (approve fact / approve credential guide / ignore) a pending context proposal (`WO-207`).
pub const METHOD_RESOLVE_CONTEXT_PROPOSAL: &str = "resolve_context_proposal";
/// Lists pinned reading-bookmark messages for an authorized remote thread (`WO-209`).
pub const METHOD_LIST_PINNED_OUTPUTS: &str = "list_pinned_outputs";
/// Pins, unpins, or clears pinned messages for an authorized remote thread (`WO-209`).
pub const METHOD_SET_PINNED_OUTPUT: &str = "set_pinned_output";
/// Internal control method invoked by `PeerRpcServer` to authorize `subscribe_thread_view`
/// against `CoreWorker` and capture the initial snapshot.
pub(crate) const METHOD_AUTHORIZE_THREAD_VIEW: &str = "__authorize_thread_view";
/// Internal control method invoked by `PeerRpcServer` to authorize `subscribe_thread_index`.
pub(crate) const METHOD_AUTHORIZE_THREAD_INDEX: &str = "__authorize_thread_index";
/// Internal control method invoked by `PeerRpcServer` to re-verify thread visibility before
/// emitting `PeerPushEvent::ThreadIndexInvalidated`.
pub(crate) const METHOD_CHECK_THREAD_INDEX_VISIBILITY: &str = "__check_thread_index_visibility";
/// Internal control method invoked by `PeerRpcServer` to authorize `read_file_bytes` before
/// offloading disk I/O to `spawn_blocking`.
pub(crate) const METHOD_AUTHORIZE_FILE_BYTES: &str = "__authorize_file_bytes";
/// Internal control method invoked by `PeerRpcServer` to re-verify grant freshness after
/// offloaded chunk I/O completes.
pub(crate) const METHOD_VERIFY_FILE_BYTES_GRANT: &str = "__verify_file_bytes_grant";

/// Capability feature flags advertised in `RemoteCapabilitiesResponse.features` (`WO-142A`).
pub const FEATURE_THREAD_INDEX_V1: &str = "thread_index_v1";
pub const FEATURE_CREATION_INTENT_V1: &str = "creation_intent_v1";
pub const FEATURE_THREAD_INDEX_EVENTS_V1: &str = "thread_index_events_v1";
pub const FEATURE_FILE_BYTES_V1: &str = "file_bytes_v1";
pub const FEATURE_DELEGATION_ROUTES_V1: &str = "delegation_routes_v1";
pub const FEATURE_ATTACHMENT_UPLOAD_V1: &str = "attachment_upload_v1";
pub const FEATURE_LIVE_CATALOG_REFRESH_V1: &str = "live_catalog_refresh_v1";
pub const FEATURE_CONTEXT_PROPOSALS_V1: &str = "context_proposals_v1";
pub const FEATURE_PINNED_OUTPUTS_V1: &str = "pinned_outputs_v1";
pub const FEATURE_THREAD_REFERENCES_V1: &str = "thread_references_v1";
pub const FEATURE_REMOTE_PERMISSION_MODE_V1: &str = "remote_permission_mode_v1";
pub const FEATURE_REMOTE_STEER_V1: &str = "remote_steer_v1";

/// Computes the canonical remote delegation `payload_hash` shared between caller and callee,
/// including optional `model_id`, `thinking_level`, `worktree_branch`, and `worktree_base_ref`
/// so distinct model/thinking/worktree parameters under the same `request_id` trigger
/// `409 Conflict` rather than false idempotent replays (`V3-04` / `V3-07`).
pub fn canonical_remote_delegate_payload_hash_with_worktree(
    shared_workspace_id: &str,
    harness: HarnessKind,
    prompt: &str,
    model_id: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
    worktree_branch: Option<&str>,
    worktree_base_ref: Option<&str>,
) -> String {
    let normalized_model = model_id.map(str::trim).filter(|s| !s.is_empty());
    let normalized_thinking = thinking_level.map(ThinkingLevel::code);
    let normalized_wt_branch = worktree_branch.map(str::trim).filter(|s| !s.is_empty());
    let normalized_wt_base = worktree_base_ref.map(str::trim).filter(|s| !s.is_empty());
    let canonical = json!({
        "shared_workspace_id": shared_workspace_id.trim(),
        "harness": harness.code(),
        "prompt": prompt,
        "model_id": normalized_model,
        "thinking_level": normalized_thinking,
        "worktree_branch": normalized_wt_branch,
        "worktree_base_ref": normalized_wt_base,
    })
    .to_string();
    compute_payload_hash(&canonical)
}

/// Computes the canonical remote delegation `payload_hash` shared between caller and callee,
/// including optional `model_id` and `thinking_level` (`V3-04`).
pub fn canonical_remote_delegate_payload_hash_with_config(
    shared_workspace_id: &str,
    harness: HarnessKind,
    prompt: &str,
    model_id: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
) -> String {
    canonical_remote_delegate_payload_hash_with_worktree(
        shared_workspace_id,
        harness,
        prompt,
        model_id,
        thinking_level,
        None,
        None,
    )
}

/// Computes the canonical remote delegation `payload_hash` when no explicit `model_id` or
/// `thinking_level` override is specified.
pub fn canonical_remote_delegate_payload_hash(
    shared_workspace_id: &str,
    harness: HarnessKind,
    prompt: &str,
) -> String {
    canonical_remote_delegate_payload_hash_with_config(
        shared_workspace_id,
        harness,
        prompt,
        None,
        None,
    )
}

/// Structured RPC error returned across the Peer RPC wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerRpcError {
    pub status_code: u16,
    pub code: String,
    pub message: String,
}

impl PeerRpcError {
    pub fn new(status_code: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status_code,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(503, "remote_host_offline", message)
    }

    /// Returns `true` when the remote host rejected the RPC because it is an older version
    /// that does not implement the requested method (`404 unknown_method` / `method_not_found` /
    /// `501`), while strictly distinguishing resource-level `404 not_found` rejections (`WO-181`).
    pub fn is_unsupported_method(&self) -> bool {
        let code = self.code.trim().to_ascii_lowercase();
        code == "unknown_method"
            || code == "method_not_found"
            || code == "unimplemented"
            || self.status_code == 501
            || (self.status_code == 404
                && (code.contains("method")
                    || self
                        .message
                        .to_ascii_lowercase()
                        .contains("unsupported peer rpc method")))
    }
}

impl fmt::Display for PeerRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{} {}] {}", self.status_code, self.code, self.message)
    }
}

impl std::error::Error for PeerRpcError {}

impl From<PeerError> for PeerRpcError {
    fn from(value: PeerError) -> Self {
        match value {
            PeerError::TrustRejected(msg) => Self::new(403, "trust_rejected", msg),
            PeerError::InvalidInput(msg) => Self::new(400, "invalid_input", msg),
            other => Self::transport(other.to_string()),
        }
    }
}

/// Multiplexed full-duplex Peer RPC wire frame sent over a length-prefixed mTLS stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerRpcFrame {
    Request {
        id: u64,
        method: String,
        #[serde(default)]
        params: Value,
    },
    Response {
        id: u64,
        ok: bool,
        status_code: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
    },
    Event {
        event: PeerPushEvent,
    },
}

/// Asynchronous server-to-client push frame carried on the same mTLS stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum PeerPushEvent {
    ThreadViewUpdate {
        subscription_id: u64,
        host_id: String,
        thread_id: String,
        update: RemoteThreadViewUpdate,
    },
    ThreadViewLagged {
        subscription_id: u64,
        host_id: String,
        thread_id: String,
        missed_from_seq: u64,
    },
    WatchTerminal {
        callback: WatchTerminalCallbackParams,
    },
    /// Lightweight invalidation hint pushed only to connections that explicitly invoked
    /// `subscribe_thread_index` (`WO-142A`). Never pushed to legacy clients.
    ThreadIndexInvalidated {
        subscription_id: u64,
        host_id: String,
    },
    /// Explicit termination notice pushed when a server-side `subscribe_thread_index` subscription
    /// ends (e.g. `grant_changed`, `grant_expired`, `unauthorized`), signaling the client that it
    /// must re-subscribe (`P1-01`).
    ThreadIndexClosed {
        subscription_id: u64,
        host_id: String,
        reason: String,
    },
}

/// Incremental live view event pushed for an actively subscribed remote thread (`M6-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "update_type", rename_all = "snake_case")]
pub enum RemoteThreadViewUpdate {
    TranscriptItemAppended {
        item: Box<SequencedTranscriptItem>,
    },
    TranscriptItemUpserted {
        item: Box<SequencedTranscriptItem>,
    },
    StreamTextDelta {
        item_id: String,
        delta: String,
    },
    ReasoningDelta {
        item_id: String,
        delta: String,
        is_summary: bool,
    },
    ToolOutputDelta {
        item_id: String,
        delta: String,
    },
    ThreadStateUpdated {
        state: ThreadRunState,
        turn_metrics: TurnMetrics,
        /// Authoritative count of active (`armed` / `pending_delivery`) child watches waiting to
        /// notify this thread (`WO-197`, matching desktop sidebar "监听中" source of truth).
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        active_watch_count: u32,
    },
    ThreadTitleUpdated {
        title: String,
    },
    TurnMetricsUpdated {
        turn_metrics: TurnMetrics,
    },
    /// New blocking approval or structured question arrived on the subscribed remote thread (`V3-06`).
    InteractionRequested {
        item: Box<SequencedTranscriptItem>,
        state: ThreadRunState,
        #[serde(default)]
        pending_interactions: Vec<PendingInteractionRef>,
    },
    /// A pending approval or structured question was resolved or settled on the remote thread (`V3-06`).
    InteractionResolved {
        interaction_id: String,
        resolution: InteractionResolution,
        state: ThreadRunState,
        #[serde(default)]
        pending_interactions: Vec<PendingInteractionRef>,
    },
    /// Pending context retention proposals changed on the subscribed remote thread (`WO-207`).
    /// Emitted only to connections that opted into `context_proposals_v1` so older clients never fail decoding.
    ContextProposalsUpdated {
        thread_id: String,
        pending_count: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pending_proposals: Vec<crate::context::ContextProposal>,
    },
    /// Pinned message bookmarks changed on the subscribed remote thread (`WO-209`).
    /// Emitted only to connections that opted into `pinned_outputs_v1` so older clients never fail decoding.
    PinnedOutputsUpdated {
        thread_id: String,
        #[serde(default)]
        pinned_outputs: Vec<crate::model::ThreadPinnedOutput>,
    },
}

/// Writes one bounded 4-byte big-endian length-prefixed JSON [`PeerRpcFrame`].
pub async fn write_rpc_frame<W>(writer: &mut W, frame: &PeerRpcFrame) -> Result<(), PeerError>
where
    W: AsyncWrite + Unpin,
{
    let payload = serde_json::to_vec(frame)
        .map_err(|err| PeerError::InvalidInput(format!("failed to encode PeerRpcFrame: {err}")))?;
    if payload.is_empty() || payload.len() > MAX_PEER_RPC_FRAME_BYTES {
        return Err(PeerError::InvalidInput(format!(
            "PeerRpcFrame size {} out of bounds (1..={MAX_PEER_RPC_FRAME_BYTES})",
            payload.len()
        )));
    }
    let len_u32 = u32::try_from(payload.len())
        .map_err(|_| PeerError::InvalidInput("PeerRpcFrame length overflow".into()))?;
    writer.write_all(&len_u32.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads one bounded 4-byte big-endian length-prefixed JSON [`PeerRpcFrame`].
/// Returns `Ok(None)` on clean EOF before the next frame header.
pub async fn read_rpc_frame<R>(reader: &mut R) -> Result<Option<PeerRpcFrame>, PeerError>
where
    R: AsyncRead + Unpin,
{
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(PeerError::Io(err.to_string())),
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_PEER_RPC_FRAME_BYTES {
        return Err(PeerError::InvalidInput(format!(
            "incoming PeerRpcFrame length {len} exceeds allowed bounds (1..={MAX_PEER_RPC_FRAME_BYTES})"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let frame: PeerRpcFrame = serde_json::from_slice(&buf)
        .map_err(|err| PeerError::InvalidInput(format!("malformed PeerRpcFrame JSON: {err}")))?;
    Ok(Some(frame))
}

/// Safe public descriptor of an enabled shared workspace (never exposes local filesystem paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSharedWorkspaceInfo {
    pub shared_workspace_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSharedWorkspacesResponse {
    pub host_id: String,
    pub workspaces: Vec<RemoteSharedWorkspaceInfo>,
}

/// Lightweight summary of a thread residing on a remote paired host (`M6-04`/`M6-05`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteThreadSummary {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub title: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    pub state: ThreadRunState,
    pub updated_label: String,
    pub updated_at_ms: i64,
    pub total_transcript_items: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_phase: Option<DelegationPhase>,
    #[serde(default)]
    pub pending_interaction_count: usize,
    /// Whether this thread is pinned on the host (`app_preferences["pinned_threads"]`, `WO-181`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_pinned: bool,
    /// Associated host scheduled task ID when created/run by a scheduled task (`WO-181`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_id: Option<String>,
    /// Associated host scheduled task display name (`WO-181`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_name: Option<String>,
    /// Archive timestamp in Unix ms when archived (`None` for active threads, `WO-181`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at_ms: Option<i64>,
    /// Authoritative count of active (`armed` / `pending_delivery`) child watches waiting to
    /// notify this thread (`WO-197`, matching desktop sidebar "监听中" source of truth).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub active_watch_count: u32,
}

impl RemoteThreadSummary {
    pub fn from_local_summary(
        host_id: &str,
        shared_workspace_id: &str,
        summary: &ThreadSummary,
    ) -> Self {
        Self {
            host_id: host_id.to_string(),
            shared_workspace_id: shared_workspace_id.to_string(),
            thread_id: summary.id.clone(),
            title: summary.title.clone(),
            harness: summary.harness,
            model_id: summary.model_id.clone(),
            thinking_level: summary.thinking_level,
            permission_mode: summary.permission_mode.clone(),
            state: summary.state.clone(),
            updated_label: summary.updated_label.clone(),
            updated_at_ms: summary.updated_at_ms,
            total_transcript_items: summary.total_transcript_items,
            parent_thread_id: summary.parent_thread_id.clone(),
            delegation_request_id: summary.delegation_request_id.clone(),
            delegation_phase: summary.delegation_phase,
            pending_interaction_count: summary.pending_interactions.len(),
            is_pinned: false,
            scheduled_task_id: None,
            scheduled_task_name: None,
            archived_at_ms: None,
            active_watch_count: 0,
        }
    }

    pub fn canonical_uri(&self) -> String {
        format!("thread://{}/{}", self.host_id, self.thread_id)
    }

    /// Converts this remote thread summary into a canonical cross-host [`ThreadReference`]
    /// (`thread://<host_id>/<thread_id>`).
    pub fn to_reference(&self) -> ThreadReference {
        ThreadReference::remote(
            self.host_id.clone(),
            self.thread_id.clone(),
            self.title.clone(),
            self.harness,
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteGetCapabilitiesParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    /// When `true`, asks the host to trigger a fast bounded refresh of live harness/model catalogs
    /// before responding (100% backwards-compatible with older clients that omit this field, `WO-206`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub refresh: bool,
}

/// Caller-scoped effective capabilities trimmed strictly by the active [`super::PeerPermissionGrant`] (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCapabilitiesResponse {
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_workspace_id: Option<String>,
    pub harnesses: Vec<HarnessKind>,
    pub models_by_harness: BTreeMap<HarnessKind, Vec<String>>,
    pub capabilities: super::PeerCapabilities,
    /// Protocol feature flags enabled for this caller under the active grant (`WO-142A`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// Request payload for Peer RPC `create_thread` (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteCreateThreadParams {
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    pub first_prompt: String,
    #[serde(default)]
    pub client_op_id: Option<String>,
    /// Structured thread references carried separately from `first_prompt` so the callee persists
    /// clean `UserMessage.content` + structured `references` chips (`WO-210`).
    /// Omitted on the wire when empty for strict compatibility with older hosts using `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<ThreadReference>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<DraftAnnotation>,
    /// Optional caller-declared creation intent (`"interactive"` -> `user_peer`, `WO-142A`).
    /// Omitted on the wire when `None` to remain 100% compatible with legacy hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_intent: Option<String>,
    /// Validated host-ingested image attachments stored under host `attachments_dir` (`WO-211A`).
    /// Omitted on the wire when empty for strict compatibility with legacy hosts using `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_attachments: Vec<ImageAttachment>,
    /// Validated host-uploaded file attachments confined strictly inside `<attachments_dir>/remote-uploads/` (`WO-211A`).
    /// Omitted on the wire when empty for strict compatibility with legacy hosts using `deny_unknown_fields`.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_remote_file_attachments",
        deserialize_with = "deserialize_remote_file_attachments"
    )]
    pub file_attachments: Vec<FilePathAttachment>,
    /// Optional requested permission / ACP execution mode applied before Turn 1 launch (`WO-211A`).
    /// Omitted on the wire when `None` for strict compatibility with legacy hosts using `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// Response returned after creating an ordinary remote thread and submitting its first message (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCreateThreadResponse {
    pub host_id: String,
    pub thread_id: String,
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    pub user_item_seq: i64,
}

/// Request payload for Peer RPC `update_thread_config` (`WO-119C-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUpdateThreadConfigParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    /// Optional updated permission / ACP execution mode (`WO-211A`).
    /// Omitted on the wire when `None` for strict compatibility with legacy hosts using `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

/// Response returned after updating a remote thread's effective model/thinking/permission config (`WO-119C-1`, `WO-211A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUpdateThreadConfigResponse {
    pub host_id: String,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

const fn default_true() -> bool {
    true
}

/// Request payload for Peer RPC `rename_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRenameThreadParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub title: String,
}

/// Response returned by Peer RPC `rename_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRenameThreadResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub title: String,
}

/// Request payload for Peer RPC `archive_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteArchiveThreadParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
}

/// Response returned by Peer RPC `archive_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteArchiveThreadResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub root_thread_id: String,
    pub archived_thread_ids: Vec<String>,
    pub archived_at_ms: i64,
}

/// Request payload for Peer RPC `unarchive_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUnarchiveThreadParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default = "default_true")]
    pub include_descendants: bool,
}

/// Response returned by Peer RPC `unarchive_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUnarchiveThreadResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub root_thread_id: String,
    pub restored_threads: Vec<RemoteThreadSummary>,
}

/// Request payload for Peer RPC `set_thread_pinned` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteSetThreadPinnedParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub pinned: bool,
}

/// Response returned by Peer RPC `set_thread_pinned` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSetThreadPinnedResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub is_pinned: bool,
}

/// Request payload for Peer RPC `fork_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteForkThreadParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub source_thread_id: String,
    #[serde(default)]
    pub fork_from_item_seq: Option<i64>,
    #[serde(default)]
    pub fork_from_item_id: Option<String>,
}

/// Response returned by Peer RPC `fork_thread` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteForkThreadResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread: RemoteThreadSummary,
    pub fork_info: crate::model::ThreadForkInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt_draft_text: Option<String>,
}

/// Sanitized remote scheduled task summary returned across Peer RPC (never exposes host paths, `WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteScheduledTaskSummary {
    pub host_id: String,
    pub task_id: String,
    pub shared_workspace_id: String,
    pub workspace_name: String,
    pub name: String,
    pub prompt: String,
    pub harness: HarnessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
    pub spec: crate::schedule::ScheduleSpec,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_status: Option<crate::schedule::ScheduledRunStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result_summary: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
    pub updated_at_ms: i64,
}

/// Request payload for Peer RPC `list_scheduled_tasks` (`WO-181`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListScheduledTasksParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
}

/// Response returned by Peer RPC `list_scheduled_tasks` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListScheduledTasksResponse {
    pub host_id: String,
    pub tasks: Vec<RemoteScheduledTaskSummary>,
}

/// Request payload for Peer RPC `run_scheduled_task` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRunScheduledTaskParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub task_id: String,
}

/// Response returned by Peer RPC `run_scheduled_task` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRunScheduledTaskResponse {
    pub host_id: String,
    pub task: RemoteScheduledTaskSummary,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub status: crate::schedule::ScheduledRunStatus,
}

/// Request payload for Peer RPC `toggle_scheduled_task` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteToggleScheduledTaskParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub task_id: String,
    pub enabled: bool,
}

/// Response returned by Peer RPC `toggle_scheduled_task` (`WO-181`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteToggleScheduledTaskResponse {
    pub host_id: String,
    pub task: RemoteScheduledTaskSummary,
}

/// Request payload for Peer RPC `list_dir` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListDirParams {
    pub shared_workspace_id: String,
    #[serde(default)]
    pub relative_path: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Single sanitized workspace directory entry returned by `list_dir` (never contains host paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDirEntry {
    pub name: String,
    pub relative_path: String,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

/// Response returned by Peer RPC `list_dir` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListDirResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub entries: Vec<RemoteDirEntry>,
    #[serde(default)]
    pub truncated: bool,
}

/// Request payload for Peer RPC `read_file` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteReadFileParams {
    pub shared_workspace_id: String,
    pub relative_path: String,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

/// Bounded read-only text preview returned by Peer RPC `read_file` (never contains host paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteReadFileResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub content: String,
    pub total_bytes: u64,
    pub truncated: bool,
    pub is_binary: bool,
}

/// Request payload for Peer RPC `read_file_bytes` (`WO-142A`, <= 192 KiB/chunk, <= 16 MiB total).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteReadFileBytesParams {
    pub shared_workspace_id: String,
    pub relative_path: String,
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<String>,
}

/// Chunked binary response returned by Peer RPC `read_file_bytes` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteReadFileBytesResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub relative_path: String,
    /// Opaque server-computed revision token for consistent multi-chunk assembly.
    pub revision: String,
    pub offset: u64,
    pub bytes_read: usize,
    pub total_bytes: u64,
    pub eof: bool,
    pub mime_hint: String,
    /// Full-file SHA-256 hex digest computed on `offset == 0` chunks; omitted on later chunks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    /// Standard RFC 4648 base64 (padded, no newlines) encoding of the chunk bytes.
    pub data_base64: String,
}

/// Request payload for Peer RPC `list_changes` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListChangesParams {
    pub thread_id: String,
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
}

/// Sanitized confirmed file-change summary returned by Peer RPC `list_changes` (never contains host paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteChangeSummary {
    pub relative_path: String,
    pub additions: usize,
    pub deletions: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_preview: Option<String>,
}

impl RemoteChangeSummary {
    /// Converts this sanitized remote change entry into a confirmed [`crate::model::UnifiedDiffFile`]
    /// for right-panel Diff rendering.
    pub fn to_unified_diff_file(&self) -> crate::model::UnifiedDiffFile {
        if let Some(ref preview) = self.diff_preview
            && !preview.trim().is_empty()
        {
            let mut parsed = crate::model::UnifiedDiffFile::from_unified_diff(
                self.relative_path.clone(),
                preview,
                true,
            );
            if parsed.additions == 0 && parsed.deletions == 0 {
                parsed.additions = self.additions;
                parsed.deletions = self.deletions;
            }
            parsed
        } else {
            crate::model::UnifiedDiffFile {
                path: self.relative_path.clone(),
                hunks: Vec::new(),
                additions: self.additions,
                deletions: self.deletions,
                confirmed: true,
            }
        }
    }
}

/// Response returned by Peer RPC `list_changes` (`WO-119C-2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListChangesResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub changes: Vec<RemoteChangeSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRemoteThreadsParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional v2 noise-reduction filter (`WO-142A`). When omitted or `false`, preserves 100%
    /// legacy `list_threads` behavior. Omitted on the wire when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_level_only: Option<bool>,
}

/// Aggregated descendant and provenance summary for a thread (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteThreadRollup {
    pub creation_origin: ThreadCreationOrigin,
    pub is_delegated: bool,
    pub direct_child_count: usize,
    pub child_count: usize,
    pub running_child_count: usize,
    pub attention_child_count: usize,
    #[serde(default)]
    pub automation_run_count: usize,
}

/// Lightweight summary of a pending approval or question on a remote paired host (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePendingInteraction {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub thread_id: String,
    pub thread_title: String,
    pub harness: HarnessKind,
    pub interaction_id: String,
    pub kind: PendingInteractionKind,
    pub summary: String,
    pub updated_at_ms: i64,
}

/// Strictly typed resolution payload sent by manual desktop UI clicks over `resolve_interaction` (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteInteractionAction {
    Approval {
        approved: bool,
        #[serde(default)]
        note: Option<String>,
    },
    Question {
        #[serde(default)]
        selected_options: Vec<String>,
        #[serde(default)]
        free_text: Option<String>,
        #[serde(default)]
        cancel: bool,
    },
    MultiQuestion {
        #[serde(default)]
        answers: Vec<crate::model::QuestionPromptAnswer>,
        #[serde(default)]
        cancel: bool,
    },
}

/// Strict request parameters for Peer RPC `resolve_interaction` (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteResolveInteractionParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub interaction_id: String,
    pub action: RemoteInteractionAction,
}

/// Idempotent response returned by Peer RPC `resolve_interaction` (`V3-06`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteResolveInteractionResponse {
    pub host_id: String,
    pub thread_id: String,
    pub interaction_id: String,
    /// `true` when this call performed the state transition; `false` when already resolved.
    pub resolved: bool,
    /// `true` when `interaction_id` had already been resolved/settled prior to this call.
    pub already_resolved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<InteractionResolution>,
    pub state: ThreadRunState,
    #[serde(default)]
    pub pending_interaction_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<PendingInteractionRef>,
}

/// Strict request payload for Peer RPC `list_context_proposals` (`WO-207`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListContextProposalsParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
}

/// Response returned by Peer RPC `list_context_proposals` (`WO-207`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteListContextProposalsResponse {
    pub host_id: String,
    pub thread_id: String,
    #[serde(default)]
    pub pending_proposals: Vec<crate::context::ContextProposal>,
}

/// Strictly typed decision payload sent over Peer RPC `resolve_context_proposal` (`WO-207`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteContextProposalDecision {
    ApproveFact {
        scope: crate::context::FactScopeKind,
        topic_key: String,
        fact_kind: crate::context::FactKind,
        content: String,
    },
    ApproveCredentialGuide {
        alias: String,
        purpose: String,
        #[serde(default)]
        allowed_actions: Vec<String>,
        #[serde(default)]
        usage_hint: String,
        #[serde(default = "default_true")]
        require_approval: bool,
    },
    Ignore,
}

/// Strict request payload for Peer RPC `resolve_context_proposal` (`WO-207`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteResolveContextProposalParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub proposal_id: String,
    pub decision: RemoteContextProposalDecision,
}

/// Idempotent response returned by Peer RPC `resolve_context_proposal` (`WO-207`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteResolveContextProposalResponse {
    pub host_id: String,
    pub thread_id: String,
    pub proposal_id: String,
    pub resolved: bool,
    pub already_resolved: bool,
    #[serde(default)]
    pub pending_proposals: Vec<crate::context::ContextProposal>,
}

/// Strict request payload for Peer RPC `list_pinned_outputs` (`WO-209`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteListPinnedOutputsParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
}

/// Response returned by Peer RPC `list_pinned_outputs` and `set_pinned_output` (`WO-209`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePinnedOutputsResponse {
    pub host_id: String,
    pub thread_id: String,
    #[serde(default)]
    pub pinned_outputs: Vec<crate::model::ThreadPinnedOutput>,
}

/// Strictly typed mutation action sent over Peer RPC `set_pinned_output` (`WO-209`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemotePinnedOutputAction {
    Pin {
        item_id: String,
        item_seq: i64,
        preview_text: String,
    },
    Unpin {
        item_id: String,
    },
    Clear,
}

/// Strict request payload for Peer RPC `set_pinned_output` (`WO-209`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteSetPinnedOutputParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub action: RemotePinnedOutputAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRemoteThreadsResponse {
    pub host_id: String,
    pub threads: Vec<RemoteThreadSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    /// Pending approval/question entries across the returned shared-workspace threads (`V3-06`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<RemotePendingInteraction>,
    /// Populated when `top_level_only = true`: per-thread descendant & origin rollup keyed by
    /// `thread_id` (`WO-142A`). Omitted when empty for full legacy wire compatibility.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thread_rollups: BTreeMap<String, RemoteThreadRollup>,
}

/// Mutually exclusive query view for Peer RPC `list_thread_index` (`WO-142A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadIndexView {
    Main,
    Children,
    Attention,
    All,
}

impl ThreadIndexView {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Children => "children",
            Self::Attention => "attention",
            Self::All => "all",
        }
    }
}

/// Explicit provenance bucket filter supported by `list_thread_index(view="all")` (`WO-142A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadOriginGroup {
    Unclassified,
    Automation,
    Delegated,
}

impl ThreadOriginGroup {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unclassified => "unclassified",
            Self::Automation => "automation",
            Self::Delegated => "delegated",
        }
    }
}

/// Status filter supported by `list_thread_index` (`WO-142A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatusFilter {
    Running,
    Attention,
}

impl ThreadStatusFilter {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Attention => "attention",
        }
    }
}

/// Strict request payload for Peer RPC `list_thread_index` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListThreadIndexParams {
    pub view: ThreadIndexView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_group: Option<ThreadOriginGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ThreadStatusFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_cursor: Option<String>,
}

const fn is_false(v: &bool) -> bool {
    !*v
}

const fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

/// One authorized row returned by Peer RPC `list_thread_index` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteThreadIndexRow {
    pub summary: RemoteThreadSummary,
    pub creation_origin: ThreadCreationOrigin,
    pub is_delegated: bool,
    pub direct_child_count: usize,
    pub child_count: usize,
    pub running_child_count: usize,
    pub attention_child_count: usize,
    #[serde(default)]
    pub automation_run_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_group_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<RemotePendingInteraction>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pending_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_cursor: Option<String>,
}

/// Paginated response returned by Peer RPC `list_thread_index` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListThreadIndexResponse {
    pub host_id: String,
    pub rows: Vec<RemoteThreadIndexRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_thread_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unclassified_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_count: Option<usize>,
}

/// Strict request payload for Peer RPC `get_thread_path` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetThreadPathParams {
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_workspace_id: Option<String>,
}

/// Lightweight authorized ancestor/target node returned by `get_thread_path` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteThreadPathNode {
    pub thread_id: String,
    pub shared_workspace_id: String,
    pub title: String,
}

/// Contiguous authorized ancestor path returned by `get_thread_path` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetThreadPathResponse {
    pub host_id: String,
    pub nodes: Vec<RemoteThreadPathNode>,
    pub complete: bool,
}

/// Strict request payload for Peer RPC `subscribe_thread_index` (`WO-142A`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeThreadIndexParams {}

/// Response returned by Peer RPC `subscribe_thread_index` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeThreadIndexResponse {
    pub host_id: String,
    pub subscription_id: u64,
}

/// Strict request payload for Peer RPC `unsubscribe_thread_index` (`WO-142A`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeThreadIndexParams {
    pub subscription_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRemoteThreadParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default = "default_read_view")]
    pub view: String,
    #[serde(default)]
    pub at_seq: Option<i64>,
    #[serde(default)]
    pub cursor_seq: Option<i64>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

fn default_read_view() -> String {
    "result".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateStartParams {
    pub request_id: String,
    #[serde(default)]
    pub payload_hash: Option<String>,
    pub shared_workspace_id: String,
    pub harness: HarnessKind,
    pub prompt: String,
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub thinking_level: Option<ThinkingLevel>,
    #[serde(default)]
    pub references: Vec<ThreadReference>,
    #[serde(default)]
    pub watch: bool,
    /// Deprecated and ignored (`WO-151`); retained for wire deserialization compatibility with
    /// older peers under `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_timeout_ms: Option<i64>,
    #[serde(default)]
    pub worktree_branch: Option<String>,
    #[serde(default)]
    pub worktree_base_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDelegateStartResponse {
    pub host_id: String,
    pub deduplicated: bool,
    pub delegation: DelegationRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateReconcileParams {
    pub request_id: String,
    pub payload_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDelegateReconcileResponse {
    pub host_id: String,
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_thread_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteDelegateStatusParams {
    #[serde(default)]
    pub delegation_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Target purpose for chunked remote attachment upload (`WO-195`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteUploadPurpose {
    Image,
    File,
}

impl RemoteUploadPurpose {
    pub const fn max_total_bytes(self) -> u64 {
        match self {
            Self::Image => super::upload::MAX_REMOTE_UPLOAD_IMAGE_BYTES,
            Self::File => super::upload::MAX_REMOTE_UPLOAD_FILE_BYTES,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::File => "file",
        }
    }
}

/// Request payload for Peer RPC `upload_attachment_begin` (`WO-195`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUploadAttachmentBeginParams {
    pub shared_workspace_id: String,
    pub purpose: RemoteUploadPurpose,
    pub file_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub total_bytes: u64,
}

/// Response returned by Peer RPC `upload_attachment_begin` (`WO-195`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUploadAttachmentBeginResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub upload_id: String,
    pub safe_file_name: String,
    pub max_chunk_bytes: usize,
    pub max_total_bytes: u64,
}

/// Request payload for Peer RPC `upload_attachment_chunk` (`WO-195`, <= 192 KiB raw per chunk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUploadAttachmentChunkParams {
    pub shared_workspace_id: String,
    pub upload_id: String,
    pub offset: u64,
    /// Standard RFC 4648 base64 (padded, no newlines) encoding of the chunk bytes.
    pub data_base64: String,
}

/// Response returned by Peer RPC `upload_attachment_chunk` (`WO-195`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUploadAttachmentChunkResponse {
    pub host_id: String,
    pub upload_id: String,
    pub received_bytes: u64,
    pub total_bytes: u64,
}

/// Request payload for Peer RPC `upload_attachment_commit` (`WO-195`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteUploadAttachmentCommitParams {
    pub shared_workspace_id: String,
    pub upload_id: String,
    /// Lowercase 64-char hex SHA-256 of the complete uploaded byte payload.
    pub expected_sha256: String,
}

/// Response returned by Peer RPC `upload_attachment_commit` (`WO-195`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteUploadAttachmentCommitResponse {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub upload_id: String,
    pub purpose: RemoteUploadPurpose,
    pub sha256: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_attachment: Option<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_attachment: Option<FilePathAttachment>,
}

/// Wire helper encoding [`FilePathAttachment::path`] under `file_path` so `policy::FORBIDDEN_REMOTE_FIELDS`
/// (`"path"`) remains strictly enforced across every remote RPC without any exception (`WO-195`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRemoteFileAttachment {
    #[serde(rename = "file_path", alias = "path")]
    path: String,
    #[serde(default)]
    is_dir: bool,
}

fn serialize_remote_file_attachments<S>(
    files: &[FilePathAttachment],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let wire: Vec<WireRemoteFileAttachment> = files
        .iter()
        .map(|f| WireRemoteFileAttachment {
            path: f.path.clone(),
            is_dir: f.is_dir,
        })
        .collect();
    wire.serialize(serializer)
}

fn deserialize_remote_file_attachments<'de, D>(
    deserializer: D,
) -> Result<Vec<FilePathAttachment>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let wire = Vec::<WireRemoteFileAttachment>::deserialize(deserializer)?;
    Ok(wire
        .into_iter()
        .map(|w| FilePathAttachment {
            path: w.path,
            is_dir: w.is_dir,
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteThreadSendParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    pub message: String,
    /// Structured thread references carried separately from `message` so the callee persists
    /// clean `UserMessage.content` + structured `references` chips (`WO-210`).
    /// Omitted on the wire when empty for strict compatibility with older hosts using `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<ThreadReference>,
    /// Structured inline annotations / quote references carried separately from `message`
    /// so the callee persists clean `UserMessage.content` + structured `annotations` (`WO-120A`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotations: Vec<DraftAnnotation>,
    /// Explicitly steers an active running turn when `true` (`WO-198` / `WO-211B`).
    /// Omitted on the wire when `false` for 100% compatibility with older hosts using `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub steer: bool,
    /// Validated host-ingested image attachments stored under host `attachments_dir` (`WO-195`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_attachments: Vec<ImageAttachment>,
    /// Validated host-uploaded file attachments confined strictly inside `<attachments_dir>/remote-uploads/` (`WO-195`).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_remote_file_attachments",
        deserialize_with = "deserialize_remote_file_attachments"
    )]
    pub file_attachments: Vec<FilePathAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteThreadCancelParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    #[serde(default)]
    pub delegation_id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWatchRegisterParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub target_thread_id: String,
    pub notify_thread_id: String,
    #[serde(default)]
    pub delegation_request_id: Option<String>,
    /// Deprecated and ignored (`WO-151`); retained for wire deserialization compatibility with
    /// older peers under `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWatchRegisterResponse {
    pub host_id: String,
    pub watch_id: String,
    pub target_thread_id: String,
    pub already_terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<WatchTerminalOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_cursor_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchTerminalCallbackParams {
    pub target_thread_id: String,
    pub notify_thread_id: String,
    #[serde(default)]
    pub delegation_request_id: Option<String>,
    pub outcome: WatchTerminalOutcome,
    #[serde(default)]
    pub result_cursor_seq: Option<i64>,
    #[serde(default)]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscribeThreadViewParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub tail_limit: Option<usize>,
    #[serde(default)]
    pub queue_capacity: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeThreadViewResponse {
    pub host_id: String,
    pub subscription_id: u64,
    pub thread: RemoteThreadSummary,
    pub snapshot: TranscriptPage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<PendingInteractionRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsubscribeThreadViewParams {
    pub subscription_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadTranscriptSnapshotParams {
    #[serde(default)]
    pub shared_workspace_id: Option<String>,
    pub thread_id: String,
    #[serde(default)]
    pub after_seq: Option<i64>,
    #[serde(default)]
    pub before_seq: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Optional active subscription ID whose server-side `Lagged` marker should be acknowledged
    /// after returning this resync snapshot (`M6-05`).
    #[serde(default)]
    pub ack_subscription_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthorizedThreadViewSnapshot {
    pub host_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_at_ms: Option<i64>,
    pub thread: RemoteThreadSummary,
    pub snapshot: TranscriptPage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_interactions: Vec<PendingInteractionRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_proposal_sig: Vec<(String, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthorizedThreadIndexSnapshot {
    pub host_id: String,
    pub grant_id: String,
    pub grant_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_at_ms: Option<i64>,
    pub visible_thread_ids: Vec<String>,
    #[serde(default)]
    pub visible_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ThreadIndexVisibilityCheckParams {
    #[serde(default)]
    pub candidate_thread_ids: Vec<String>,
    #[serde(default)]
    pub full_refresh: bool,
    #[serde(default)]
    pub include_digest: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ThreadIndexVisibilityCheckResponse {
    pub authorized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_at_ms: Option<i64>,
    #[serde(default)]
    pub visible_thread_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthorizedFileBytesScope {
    pub host_id: String,
    pub shared_workspace_id: String,
    pub local_root: String,
    pub root_identity: String,
    pub grant_id: String,
    pub grant_version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_at_ms: Option<i64>,
    /// Actual path relative to `local_root` for `scoped_fs` when serving a virtual path such as a
    /// thread-scoped image attachment (`WO-208`). `None` reads `req.relative_path` directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_relative_path: Option<String>,
    /// Canonical relative path echoed back in `RemoteReadFileBytesResponse.relative_path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_relative_path: Option<String>,
    /// Authorized `thread_id` when serving a thread-scoped image attachment (`WO-208`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_thread_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifyFileBytesGrantParams {
    pub shared_workspace_id: String,
    pub grant_id: String,
    pub grant_version: i64,
    pub root_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_disk_rel_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifyFileBytesGrantResponse {
    pub authorized: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rpc_frame_roundtrip_and_size_bound_enforced() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let req = PeerRpcFrame::Request {
            id: 7,
            method: METHOD_LIST_SHARED_WORKSPACES.into(),
            params: json!({}),
        };
        write_rpc_frame(&mut client, &req).await.expect("write frame");
        let decoded = read_rpc_frame(&mut server)
            .await
            .expect("read frame")
            .expect("some frame");
        assert_eq!(decoded, req);

        // Oversized length prefix must be rejected before allocation.
        let oversized = ((MAX_PEER_RPC_FRAME_BYTES as u32) + 1).to_be_bytes();
        client.write_all(&oversized).await.unwrap();
        client.flush().await.unwrap();
        let err = read_rpc_frame(&mut server)
            .await
            .expect_err("oversized frame must fail");
        assert!(matches!(err, PeerError::InvalidInput(_)));
    }

    #[test]
    fn v3_04_canonical_remote_delegate_payload_hash_distinguishes_model_and_thinking() {
        let base = canonical_remote_delegate_payload_hash("sws-1", HarnessKind::Codex, "check");
        let base_explicit_none = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            None,
            None,
        );
        assert_eq!(base, base_explicit_none);

        let with_model_a = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            Some("gpt-5.3-codex"),
            Some(ThinkingLevel::High),
        );
        let with_model_b = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            Some("gpt-5.2-codex"),
            Some(ThinkingLevel::High),
        );
        let with_thinking_low = canonical_remote_delegate_payload_hash_with_config(
            "sws-1",
            HarnessKind::Codex,
            "check",
            Some("gpt-5.3-codex"),
            Some(ThinkingLevel::Low),
        );
        assert_ne!(base, with_model_a);
        assert_ne!(with_model_a, with_model_b);
        assert_ne!(with_model_a, with_thinking_low);
    }

    #[test]
    fn wo_120a_remote_send_prompt_preserves_structured_annotations() {
        let quote_ref = DraftAnnotation::new("q-1", "msg-1", 0..12, "hello world!", "");
        let ann = DraftAnnotation::new("a-1", "msg-2", 4..16, "retry_policy", "这里需要退避上限");
        let params = RemoteThreadSendParams {
            shared_workspace_id: Some("sws-alpha".into()),
            thread_id: "thr-remote-1".into(),
            message: "请结合引用与批注修改".into(),
            references: Vec::new(),
            annotations: vec![quote_ref.clone(), ann.clone()],
            steer: false,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        };

        let encoded = serde_json::to_string(&params).expect("serialize params with annotations");
        assert!(encoded.contains("\"annotations\""));
        assert!(!encoded.contains("\"references\""));
        assert!(!encoded.contains("\"steer\""));
        let decoded: RemoteThreadSendParams =
            serde_json::from_str(&encoded).expect("deserialize params with annotations");
        assert_eq!(decoded, params);
        assert_eq!(decoded.annotations.len(), 2);
        assert!(decoded.annotations[0].is_quote_only());
        assert!(!decoded.annotations[1].is_quote_only());
        assert!(!decoded.steer);

        // Empty annotations and steer=false must be omitted on the wire for strict compatibility with older peers.
        let plain = RemoteThreadSendParams {
            shared_workspace_id: None,
            thread_id: "thr-remote-2".into(),
            message: "普通消息".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            steer: false,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        };
        let plain_json = serde_json::to_string(&plain).expect("serialize plain params");
        assert!(!plain_json.contains("\"references\""));
        assert!(!plain_json.contains("\"annotations\""));
        assert!(!plain_json.contains("\"steer\""));
        assert!(!plain_json.contains("\"image_attachments\""));
        assert!(!plain_json.contains("\"file_attachments\""));

        // Explicit steer=true roundtrips cleanly on the wire (`WO-198`).
        let steered = RemoteThreadSendParams {
            shared_workspace_id: Some("sws-alpha".into()),
            thread_id: "thr-remote-3".into(),
            message: "请先修复测试".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            steer: true,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        };
        let steered_json = serde_json::to_string(&steered).expect("serialize steered params");
        assert!(steered_json.contains("\"steer\":true"));
        let steered_decoded: RemoteThreadSendParams =
            serde_json::from_str(&steered_json).expect("deserialize steered params");
        assert_eq!(steered_decoded, steered);
        assert!(steered_decoded.steer);

        // Legacy payload without `annotations` or `steer` fields must still deserialize cleanly.
        let legacy_json = r#"{"shared_workspace_id":"sws-alpha","thread_id":"thr-legacy","message":"hi"}"#;
        let legacy_decoded: RemoteThreadSendParams =
            serde_json::from_str(legacy_json).expect("deserialize legacy params without annotations");
        assert_eq!(legacy_decoded.thread_id, "thr-legacy");
        assert_eq!(legacy_decoded.message, "hi");
        assert!(legacy_decoded.annotations.is_empty());
        assert!(!legacy_decoded.steer);
    }

    #[test]
    fn wo197_protocol_backward_compatible_active_watch_count() {
        // 1. Legacy RemoteThreadSummary without `active_watch_count` defaults to 0.
        let legacy_summary_json = json!({
            "host_id": "wb-legacy",
            "shared_workspace_id": "sws-1",
            "thread_id": "thr-1",
            "title": "Supervisor",
            "harness": HarnessKind::Codex,
            "state": ThreadRunState::Completed,
            "updated_label": "刚刚",
            "updated_at_ms": 1700000000000_i64,
            "total_transcript_items": 3
        });
        let parsed_summary: RemoteThreadSummary =
            serde_json::from_value(legacy_summary_json).expect("legacy RemoteThreadSummary");
        assert_eq!(parsed_summary.active_watch_count, 0);
        let serialized_zero =
            serde_json::to_string(&parsed_summary).expect("serialize zero watch summary");
        assert!(
            !serialized_zero.contains("\"active_watch_count\""),
            "zero active_watch_count should be omitted on the wire"
        );

        let mut watching_summary = parsed_summary.clone();
        watching_summary.active_watch_count = 2;
        let serialized_two =
            serde_json::to_string(&watching_summary).expect("serialize watching summary");
        assert!(serialized_two.contains("\"active_watch_count\":2"));
        let roundtrip_summary: RemoteThreadSummary =
            serde_json::from_str(&serialized_two).expect("roundtrip watching summary");
        assert_eq!(roundtrip_summary.active_watch_count, 2);

        // 2. Legacy PeerPushEvent::ThreadViewUpdate(ThreadStateUpdated) without `active_watch_count` defaults to 0.
        let legacy_push_json = json!({
            "event_type": "thread_view_update",
            "subscription_id": 7,
            "host_id": "wb-legacy",
            "thread_id": "thr-1",
            "update": {
                "update_type": "thread_state_updated",
                "state": "Completed",
                "turn_metrics": TurnMetrics::default()
            }
        });
        let parsed_push: PeerPushEvent =
            serde_json::from_value(legacy_push_json).expect("legacy ThreadStateUpdated push");
        match parsed_push {
            PeerPushEvent::ThreadViewUpdate {
                update:
                    RemoteThreadViewUpdate::ThreadStateUpdated {
                        state,
                        active_watch_count,
                        ..
                    },
                ..
            } => {
                assert_eq!(state, ThreadRunState::Completed);
                assert_eq!(active_watch_count, 0);
            }
            other => panic!("unexpected push event: {other:?}"),
        }

        let watching_push = PeerPushEvent::ThreadViewUpdate {
            subscription_id: 7,
            host_id: "wb-new".into(),
            thread_id: "thr-1".into(),
            update: RemoteThreadViewUpdate::ThreadStateUpdated {
                state: ThreadRunState::Completed,
                turn_metrics: TurnMetrics::default(),
                active_watch_count: 1,
            },
        };
        let encoded_push = serde_json::to_string(&watching_push).expect("encode watching push");
        assert!(encoded_push.contains("\"active_watch_count\":1"));
        let decoded_push: PeerPushEvent =
            serde_json::from_str(&encoded_push).expect("decode watching push");
        assert_eq!(decoded_push, watching_push);
    }
}
