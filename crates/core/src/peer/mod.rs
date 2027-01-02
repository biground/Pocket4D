//! Multi-host peer security foundation (`M6-01`..`M6-03`).
//!
//! Provides the shared security and authorization substrate reused by both M6 Tailscale direct
//! connections and M7 cloud relay tunnels:
//! - [`identity`]: local Ed25519 host keypair, self-signed X.509 certificate, DER SHA-256
//!   fingerprint, and restricted-permission disk persistence (Windows current-user SID DACL).
//! - [`pairing`]: out-of-band one-time pairing codes (`wbpair1:<base64url>`), nonce replay
//!   protection, expiry validation, and mutual pairing persistence.
//! - [`mtls`]: reusable generic `rustls` TLS 1.3 mTLS acceptor/connector (`AsyncRead + AsyncWrite + Unpin`)
//!   with pinned DER SHA-256 certificate verification, live revocation checks, disabled session
//!   resumption, and disabled 0-RTT.
//! - [`tailnet`]: Tailscale Tailnet interface discovery (`100.64.0.0/10` / `fd7a:115c:a1e0::/48`)
//!   and strict listener bind policy rejecting `0.0.0.0` / `::` and non-tailnet addresses.
//! - [`policy`]: `shared_workspace_id` whitelist enforcement and strict remote RPC payload
//!   sanitization rejecting arbitrary local paths, custom executables, `env`, and approval/sandbox
//!   escalation fields.

pub mod grant;
pub mod identity;
pub mod mtls;
pub mod pairing;
pub mod policy;
pub mod relay_client;
pub mod relay_link;
pub mod remote_view;
pub mod rpc;
pub mod runtime;
pub mod scoped_fs;
pub mod service;
pub mod tailnet;
pub mod upload;
pub mod view_stream;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use grant::{
    LEGACY_PAIRING_V2_PREFIX, LEGACY_SB_PAIRING_V2_PREFIX, PAIRING_V2_PREFIX, PAIRING_V2_VERSION,
    PairingV2Payload, PairingV2Summary, PeerCapabilities, PeerCapabilityKind, PeerContext,
    PeerGrantDraft, PeerInviteRedeemRequest, PeerInviteRedeemResponse,
    PeerInviteRedeemValidationError, PeerPermissionGrant, ValidatedPeerInviteRedeem,
    constant_time_eq_ascii, decode_pairing_v2_code, encode_pairing_v2_code,
    generate_pairing_v2_secret_hex, hash_pairing_secret_hex, is_pairing_v2_code_prefix,
    validate_grant_draft, validate_peer_invite_redeem_response,
};
pub use identity::{
    HostIdentity, HostIdentitySummary, PEER_CERT_FILE_NAME, PEER_KEY_FILE_NAME,
    PEER_META_FILE_NAME, normalize_sha256_hex, peer_dns_name, sha256_hex,
};
pub use scoped_fs::{
    DEFAULT_REMOTE_FILE_CHUNK_BYTES, MAX_REMOTE_FILE_BYTES_TOTAL, MAX_REMOTE_FILE_CHUNK_BYTES,
    ScopedDirEntry, ScopedDirListing, ScopedFileChunkRead, ScopedFileChunkRequest, ScopedFileRead,
    ScopedFsError, ScopedPath, compute_workspace_root_identity, decode_standard_base64_strict,
    list_scoped_dir_entries, normalize_scoped_relative_path, read_scoped_file_bounded,
    read_scoped_file_chunk, resolve_scoped_workspace_path, sniff_mime_hint,
};
pub use mtls::{
    AcceptedPeerStream, AuthenticatedClientStream, AuthenticatedServerStream, LivePeerTrustStore,
    PAIR_ALPN_PROTOCOL, PEER_ALPN_PROTOCOL, PeerMtlsAcceptor, PeerMtlsConnector, PeerTrustStore,
    TrustedPeer, build_mtls_client_config, build_mtls_server_config,
    build_pair_enrollment_client_config, build_pair_enrollment_server_config,
    derive_peer_identity_from_cert_der, peer_server_name,
};
pub use pairing::{
    DEFAULT_PAIRING_TTL_MS, IssuedPairingCode, LEGACY_PAIRING_CODE_PREFIX,
    LEGACY_SB_PAIRING_CODE_PREFIX, PAIRING_CODE_PREFIX, PAIRING_CODE_VERSION, PairingNonceRegistry,
    PairingPayload, consume_peer_pairing_code_into_db, decode_pairing_code, encode_pairing_code,
    is_pairing_v1_code_prefix,
};
pub use policy::{
    AuthorizedRemoteAction, AuthorizedRemoteRequest, FORBIDDEN_REMOTE_FIELDS, PeerPolicyRejection,
    RemoteDelegateRequest, RemotePeerRequest, RemoteThreadReadRequest, audit_remote_json_value,
    audit_remote_json_value_for_method, authorize_remote_request_json,
    dispatch_authorized_remote_request, validate_opaque_remote_id,
};
pub use relay_client::{
    HEADER_RELAY_AUTH_TOKEN, HEADER_TUNNEL_TOKEN, LEGACY_HEADER_RELAY_AUTH_TOKEN, ParsedRelayUrl,
    RelayRegistrationHandle, RelayRegistrationState, RelayTlsConfig, RelayWsTransport,
    WsOpaqueStream, dial_peer_via_relay, dial_peer_via_relay_with_token, open_relay_dial_stream,
    open_relay_dial_stream_with_token, relay_close_codes, spawn_relay_registration_daemon,
    spawn_relay_registration_daemon_with_token, validate_relay_url,
};
pub use relay_link::{
    LEGACY_RELAY_LINK_PREFIXES, MAX_RELAY_LINK_LEN, MAX_RELAY_TOKEN_LEN, RELAY_LINK_PREFIX,
    RELAY_LINK_SCHEME, RelayConnectionLink, RelayLinkParseError, format_relay_connection_link,
    parse_relay_connection_link, validate_relay_token,
};
pub use remote_view::{
    ActiveRemoteThreadView, RemoteHostThreadsPage, RemoteHostViewManager, RemoteResyncReason,
    RemoteViewPushOutcome, RemoteViewSubscriptionRef, is_strictly_ascending_unique,
    merge_transcript_items_by_seq,
};
pub use rpc::{
    FEATURE_ATTACHMENT_UPLOAD_V1, FEATURE_CONTEXT_PROPOSALS_V1, FEATURE_CREATION_INTENT_V1,
    FEATURE_DELEGATION_ROUTES_V1, FEATURE_FILE_BYTES_V1, FEATURE_LIVE_CATALOG_REFRESH_V1,
    FEATURE_PINNED_OUTPUTS_V1, FEATURE_REMOTE_PERMISSION_MODE_V1, FEATURE_REMOTE_STEER_V1,
    FEATURE_THREAD_INDEX_EVENTS_V1, FEATURE_THREAD_INDEX_V1, FEATURE_THREAD_REFERENCES_V1,
    GetThreadPathParams, GetThreadPathResponse, ListRemoteThreadsParams, ListRemoteThreadsResponse,
    ListSharedWorkspacesResponse, ListThreadIndexParams, ListThreadIndexResponse,
    MAX_PEER_RPC_FRAME_BYTES, MAX_REMOTE_THREAD_INDEX_RESPONSE_BYTES, METHOD_ARCHIVE_THREAD,
    METHOD_CREATE_THREAD, METHOD_DELEGATE_RECONCILE, METHOD_DELEGATE_START,
    METHOD_DELEGATE_STATUS, METHOD_FORK_THREAD, METHOD_GET_CAPABILITIES, METHOD_GET_THREAD_PATH,
    METHOD_LIST_CHANGES, METHOD_LIST_CONTEXT_PROPOSALS, METHOD_LIST_DIR,
    METHOD_LIST_PINNED_OUTPUTS, METHOD_LIST_SCHEDULED_TASKS, METHOD_LIST_SHARED_WORKSPACES,
    METHOD_LIST_THREAD_INDEX, METHOD_LIST_THREADS, METHOD_READ_FILE, METHOD_READ_FILE_BYTES,
    METHOD_READ_THREAD, METHOD_RENAME_THREAD, METHOD_RESOLVE_CONTEXT_PROPOSAL,
    METHOD_RESOLVE_INTERACTION, METHOD_RUN_SCHEDULED_TASK, METHOD_SET_PINNED_OUTPUT,
    METHOD_SET_THREAD_PINNED,
    METHOD_SUBSCRIBE_THREAD_INDEX, METHOD_SUBSCRIBE_THREAD_VIEW, METHOD_THREAD_CANCEL,
    METHOD_THREAD_SEND, METHOD_THREAD_TRANSCRIPT_SNAPSHOT, METHOD_TOGGLE_SCHEDULED_TASK,
    METHOD_UNARCHIVE_THREAD, METHOD_UNSUBSCRIBE_THREAD_INDEX, METHOD_UNSUBSCRIBE_THREAD_VIEW,
    METHOD_UPDATE_THREAD_CONFIG, METHOD_UPLOAD_ATTACHMENT_BEGIN, METHOD_UPLOAD_ATTACHMENT_CHUNK,
    METHOD_UPLOAD_ATTACHMENT_COMMIT, METHOD_WATCH_REGISTER, METHOD_WATCH_TERMINAL_CALLBACK,
    PeerPushEvent, PeerRpcError, PeerRpcFrame, ReadRemoteThreadParams, RemoteArchiveThreadParams,
    RemoteArchiveThreadResponse, RemoteCapabilitiesResponse, RemoteChangeSummary,
    RemoteContextProposalDecision, RemoteCreateThreadParams, RemoteCreateThreadResponse,
    RemoteDelegateReconcileParams, RemoteDelegateReconcileResponse, RemoteDelegateStartParams,
    RemoteDelegateStartResponse, RemoteDelegateStatusParams, RemoteDirEntry,
    RemoteForkThreadParams, RemoteForkThreadResponse, RemoteGetCapabilitiesParams,
    RemoteInteractionAction, RemoteListChangesParams, RemoteListChangesResponse,
    RemoteListContextProposalsParams, RemoteListContextProposalsResponse, RemoteListDirParams,
    RemoteListDirResponse, RemoteListPinnedOutputsParams, RemoteListScheduledTasksParams,
    RemoteListScheduledTasksResponse, RemotePendingInteraction, RemotePinnedOutputAction,
    RemotePinnedOutputsResponse, RemoteReadFileBytesParams, RemoteReadFileBytesResponse,
    RemoteReadFileParams, RemoteReadFileResponse, RemoteRenameThreadParams,
    RemoteRenameThreadResponse, RemoteResolveContextProposalParams,
    RemoteResolveContextProposalResponse, RemoteResolveInteractionParams,
    RemoteResolveInteractionResponse, RemoteRunScheduledTaskParams, RemoteRunScheduledTaskResponse,
    RemoteScheduledTaskSummary, RemoteSetPinnedOutputParams, RemoteSetThreadPinnedParams,
    RemoteSetThreadPinnedResponse, RemoteSharedWorkspaceInfo,
    RemoteThreadCancelParams, RemoteThreadIndexRow, RemoteThreadPathNode, RemoteThreadRollup,
    RemoteThreadSendParams, RemoteThreadSummary, RemoteThreadViewUpdate,
    RemoteToggleScheduledTaskParams, RemoteToggleScheduledTaskResponse,
    RemoteUnarchiveThreadParams, RemoteUnarchiveThreadResponse, RemoteUpdateThreadConfigParams,
    RemoteUpdateThreadConfigResponse, RemoteUploadAttachmentBeginParams,
    RemoteUploadAttachmentBeginResponse, RemoteUploadAttachmentChunkParams,
    RemoteUploadAttachmentChunkResponse, RemoteUploadAttachmentCommitParams,
    RemoteUploadAttachmentCommitResponse, RemoteUploadPurpose, RemoteWatchRegisterParams,
    RemoteWatchRegisterResponse, SubscribeThreadIndexParams, SubscribeThreadIndexResponse,
    SubscribeThreadViewParams, SubscribeThreadViewResponse, ThreadIndexView, ThreadOriginGroup,
    ThreadStatusFilter, ThreadTranscriptSnapshotParams, UnsubscribeThreadIndexParams,
    UnsubscribeThreadViewParams, WatchTerminalCallbackParams,
    canonical_remote_delegate_payload_hash, read_rpc_frame, write_rpc_frame,
};
pub use upload::{
    CommittedRemoteUpload, MAX_ACTIVE_UPLOADS_GLOBAL, MAX_ACTIVE_UPLOADS_PER_CALLER,
    MAX_REMOTE_FILE_ATTACHMENTS_PER_MESSAGE, MAX_REMOTE_UPLOAD_CHUNK_BASE64_LEN,
    MAX_REMOTE_UPLOAD_CHUNK_BYTES, MAX_REMOTE_UPLOAD_FILE_BYTES, MAX_REMOTE_UPLOAD_IMAGE_BYTES,
    REMOTE_UPLOAD_SESSION_TTL_MS, REMOTE_UPLOAD_STAGING_SUBDIR, REMOTE_UPLOADS_SUBDIR,
    RemoteUploadError, RemoteUploadStore, sanitize_remote_upload_filename,
    validate_remote_send_file_attachments, validate_remote_send_file_attachments_for_workspace,
    validate_remote_send_image_attachments,
};
pub use runtime::{
    AcpLiveDiscoverySpec, ActiveRemoteIndexSubHandle, ActiveRemoteStreamHandle,
    ConnectedPeerClient, PeerDialTarget, PeerNetworkRuntime, PeerRuntimeShared,
    RemoteIndexWatchSignal, RemoteViewStreamSignal, classify_endpoint_transport,
    connect_peer_endpoints, connect_peer_with_fallback, connect_peer_with_fallback_with_token,
    relay_token_for_target_url, send_watch_terminal_callback,
    alloc_atomic_remote_ext_seq, spawn_remote_thread_index_watch_task,
    spawn_remote_thread_stream_task,
};
pub(crate) use service::DEFAULT_RPC_CALL_TIMEOUT;
pub use service::{
    PeerInviteRedeemError, PeerRpcBackend, PeerRpcClient, PeerRpcServer, PeerRpcServerMetrics,
    accept_and_serve_stream, handle_pair_enrollment_stream, redeem_peer_invite_over_stream,
    redeem_peer_invite_over_stream_detailed, redeem_peer_invite_over_tls,
    redeem_peer_invite_over_tls_detailed, redeem_peer_invite_over_tls_with_relay_token,
    serve_mtls_stream,
};
pub use tailnet::{
    PeerBindError, bind_peer_tcp_listener, discover_local_interface_tailnet_ips,
    discover_tailnet_ips, is_tailnet_ip, is_tailnet_ipv4, is_tailnet_ipv6,
    parse_tailscale_status_json, select_default_peer_bind_addr, validate_peer_bind_addr,
};
pub use view_stream::{
    REMOTE_DELTA_COALESCE_MAX_BYTES, REMOTE_DELTA_COALESCE_WINDOW, RemoteDeltaChannel,
    RemoteDeltaCoalescer, ThreadIndexEventImpact, classify_thread_index_event,
    matches_remote_thread_index_filter, matches_remote_thread_view_filter,
};

/// Persisted paired remote host record stored in SQLite `paired_peers` (`Schema v7`, `M6-01`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeerRecord {
    pub host_id: String,
    pub display_name: String,
    pub cert_sha256: String,
    pub endpoints: Vec<String>,
    pub relay_url: Option<String>,
    pub paired_at_ms: i64,
    pub revoked: bool,
    pub updated_at_ms: i64,
}

/// Returns `true` iff `peer` represents a controllable remote desktop host that this desktop can
/// actively dial (via at least one non-empty direct endpoint or a non-empty `relay_url`), rather
/// than a mobile or purely inbound-only client (`WO-168`).
///
/// - Mobile clients (`mobile/peer-client`) and one-way inbound `p4dpair2:` invite redeemers are
///   persisted by `redeem_peer_invite_tx` with `endpoints = []` and `relay_url = None` (whereas
///   mutual desktop-to-desktop pairing preserves previously saved outbound addresses).
/// - Controllable desktop hosts paired via `p4dpair1:` or outbound `p4dpair2:` — including
///   Relay-only NAT desktop hosts — carry at least one non-empty direct endpoint or `relay_url`.
/// - Explicit mobile-prefixed `host_id` identifiers (`mobile-`, `android-`, `ios-`, `phone-`) are
///   also excluded defensively.
/// - `revoked` is intentionally NOT checked here so revoked controllable desktop hosts keep their
///   `WO-015` revoked tab/banner state; active-only callers continue checking `!peer.revoked`.
pub fn is_controllable_remote_host(peer: &PairedPeerRecord) -> bool {
    let host_id = peer.host_id.trim();
    if host_id.is_empty() {
        return false;
    }
    let lowered = host_id.to_ascii_lowercase();
    if lowered.starts_with("mobile-")
        || lowered.starts_with("android-")
        || lowered.starts_with("ios-")
        || lowered.starts_with("phone-")
    {
        return false;
    }
    let has_direct_endpoint = peer.endpoints.iter().any(|ep| !ep.trim().is_empty());
    let has_relay_url = peer
        .relay_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    has_direct_endpoint || has_relay_url
}

/// Persisted shared workspace whitelist entry stored in SQLite `shared_workspaces` (`Schema v7`, `M6-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedWorkspaceRecord {
    pub shared_workspace_id: String,
    pub project_id: String,
    pub enabled: bool,
    pub updated_at_ms: i64,
}

/// Server-resolved local project backing an authorized `shared_workspace_id` (`M6-03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedSharedWorkspace {
    pub shared_workspace_id: String,
    pub project_id: String,
    pub project_name: String,
    pub local_path: String,
}

/// Unified error returned by peer identity, pairing, mTLS, and tailnet helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerError {
    InvalidInput(String),
    Io(String),
    Crypto(String),
    PairingExpired,
    PairingNonceUnknown,
    PairingNonceAlreadyUsed,
    SelfPairingForbidden,
    TrustRejected(String),
    BindRejected(PeerBindError),
    Store(String),
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => write!(f, "invalid peer input: {msg}"),
            Self::Io(msg) => write!(f, "peer I/O error: {msg}"),
            Self::Crypto(msg) => write!(f, "peer crypto/TLS error: {msg}"),
            Self::PairingExpired => f.write_str("pairing code has expired"),
            Self::PairingNonceUnknown => f.write_str("pairing nonce is unknown or expired"),
            Self::PairingNonceAlreadyUsed => f.write_str("pairing nonce has already been consumed"),
            Self::SelfPairingForbidden => f.write_str("cannot pair a host with itself"),
            Self::TrustRejected(msg) => write!(f, "peer trust verification failed: {msg}"),
            Self::BindRejected(err) => write!(f, "peer bind address rejected: {err}"),
            Self::Store(msg) => write!(f, "peer store error: {msg}"),
        }
    }
}

impl std::error::Error for PeerError {}

impl From<std::io::Error> for PeerError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

impl From<crate::store::StoreError> for PeerError {
    fn from(value: crate::store::StoreError) -> Self {
        Self::Store(value.to_string())
    }
}

impl From<PeerBindError> for PeerError {
    fn from(value: PeerBindError) -> Self {
        Self::BindRejected(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_peer(
        host_id: &str,
        display_name: &str,
        endpoints: Vec<&str>,
        relay_url: Option<&str>,
        revoked: bool,
    ) -> PairedPeerRecord {
        PairedPeerRecord {
            host_id: host_id.to_string(),
            display_name: display_name.to_string(),
            cert_sha256: "a".repeat(64),
            endpoints: endpoints.into_iter().map(str::to_string).collect(),
            relay_url: relay_url.map(str::to_string),
            paired_at_ms: 1_750_000_000_000,
            revoked,
            updated_at_ms: 1_750_000_000_000,
        }
    }

    #[test]
    fn wo168_is_controllable_remote_host_filters_mobile_and_preserves_direct_and_relay_desktops() {
        // Inbound Android/mobile client redeemed via `redeem_peer_invite_tx`: `wb-*` host_id,
        // empty endpoints, relay_url = None -> NOT controllable.
        let android_mobile = make_peer("wb-9f8e7d6c5b4a3210", "Xiaomi 2512BPNDAC", vec![], None, false);
        assert!(!is_controllable_remote_host(&android_mobile));

        // Whitespace-only endpoints / relay_url must not count as dialable.
        let whitespace_only = make_peer(
            "wb-1111222233334444",
            "Inbound Blank",
            vec!["", "   "],
            Some("   "),
            false,
        );
        assert!(!is_controllable_remote_host(&whitespace_only));

        // Empty host_id and explicit mobile host_id prefixes are rejected even if dial info exists.
        assert!(!is_controllable_remote_host(&make_peer(
            "   ",
            "Empty Id",
            vec!["100.64.0.10:41234"],
            None,
            false,
        )));
        for mobile_id in [
            "mobile-pixel-9",
            "android-xiaomi-15",
            "ios-iphone-16",
            "phone-01",
            "MOBILE-UPPER",
        ] {
            assert!(
                !is_controllable_remote_host(&make_peer(
                    mobile_id,
                    "Phone",
                    vec!["100.64.0.10:41234"],
                    Some("wss://relay.example.com"),
                    false,
                )),
                "mobile-prefixed host_id '{mobile_id}' must never be treated as controllable"
            );
        }

        // Direct Tailscale/LAN desktop host (p4dpair1 / p4dpair2) -> controllable.
        let direct_desktop = make_peer(
            "wb-aaaa1111bbbb2222",
            "Office-Desktop",
            vec!["100.64.0.10:41234"],
            None,
            false,
        );
        assert!(is_controllable_remote_host(&direct_desktop));

        // Relay-only NAT desktop host (p4dpair1 / p4dpair2, empty endpoints + relay_url) -> controllable.
        let relay_only_desktop = make_peer(
            "wb-cccc3333dddd4444",
            "Home-Relay-Mac",
            vec![],
            Some("wss://relay.example.com"),
            false,
        );
        assert!(is_controllable_remote_host(&relay_only_desktop));

        // Hybrid desktop host (both direct endpoint and relay_url) -> controllable.
        let hybrid_desktop = make_peer(
            "wb-eeee5555ffff6666",
            "Studio-Linux",
            vec!["100.64.0.20:41234"],
            Some("wss://relay.example.com"),
            false,
        );
        assert!(is_controllable_remote_host(&hybrid_desktop));

        // Revoked controllable desktop keeps controllable classification for WO-015 revoked tab UX,
        // while revoked mobile stays hidden.
        let revoked_desktop = make_peer(
            "wb-7777888899990000",
            "Old-Mac-Mini",
            vec!["100.64.0.30:41234"],
            None,
            true,
        );
        assert!(is_controllable_remote_host(&revoked_desktop));
        let revoked_mobile = make_peer("wb-9f8e7d6c5b4a3210", "Xiaomi Old", vec![], None, true);
        assert!(!is_controllable_remote_host(&revoked_mobile));
    }
}
