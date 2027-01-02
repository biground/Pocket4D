use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize};

use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use super::super::peer_rpc::{
    classify_peer_invite_redeem_error, classify_redeem_validation_error,
};
use super::super::*;
use crate::peer::{
    HostIdentity, LEGACY_PAIRING_V2_PREFIX, LEGACY_SB_PAIRING_V2_PREFIX, PAIRING_V2_PREFIX,
    PAIRING_V2_VERSION, PairingV2Summary, PeerCapabilities, PeerGrantDraft,
    build_pair_enrollment_server_config, decode_pairing_v2_code, encode_pairing_v2_code,
    generate_pairing_v2_secret_hex, hash_pairing_secret_hex,
    redeem_peer_invite_over_tls_detailed, validate_peer_invite_redeem_response,
};
use crate::store::{CreatePeerInviteParams, RedeemPeerInviteParams};

static WO162_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo162_temp_dir(tag: &str) -> PathBuf {
    let seq = WO162_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo162-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo162 temp dir");
    dir
}

fn recv_matching<F, T>(handle: &CoreHandle, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(seq) = handle.recv_event_timeout(remaining.min(Duration::from_millis(80)))
            && let Some(found) = pred(seq.event)
        {
            return found;
        }
    }
    panic!("timed out waiting for expected CoreEvent after {timeout:?}");
}

fn spawn_peer_server_node(dir: &Path, name: &str) -> (CoreHandle, String, String, SocketAddr) {
    let node_dir = dir.join(name);
    std::fs::create_dir_all(&node_dir).expect("create node dir");
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(node_dir.join("peer_identity")))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file(node_dir.join(format!("{name}.sqlite")), cfg);
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    handle.try_send(UiCommand::GetLocalHostIdentity).unwrap();
    let identity = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::LocalHostIdentityLoaded(id) => Some(id),
        _ => None,
    });
    (handle, host_id, identity.cert_sha256, listen_addr)
}

fn spawn_desktop_consumer_node(dir: &Path, name: &str) -> (CoreHandle, String, String) {
    let node_dir = dir.join(name);
    std::fs::create_dir_all(&node_dir).expect("create consumer dir");
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(node_dir.join("peer_identity")));
    let handle = CoreRuntime::spawn_file(node_dir.join(format!("{name}.sqlite")), cfg);
    handle.try_send(UiCommand::GetLocalHostIdentity).unwrap();
    let identity = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::LocalHostIdentityLoaded(id) => Some(id),
        _ => None,
    });
    (handle, identity.host_id, identity.cert_sha256)
}

fn open_and_share_ws(handle: &CoreHandle, ws_dir: &Path, shared_ws_id: &str) -> String {
    std::fs::create_dir_all(ws_dir).unwrap();
    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let project = recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project),
        _ => None,
    });
    handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project.id.clone(),
            shared_workspace_id: Some(shared_ws_id.to_string()),
            enabled: true,
        })
        .unwrap();
    recv_matching(handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.shared_workspace_id == shared_ws_id =>
        {
            Some(())
        }
        _ => None,
    });
    project.id
}

fn sample_grant_draft(ws_ids: &[&str], capabilities: PeerCapabilities) -> PeerGrantDraft {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
    PeerGrantDraft {
        allow_all_workspaces: false,
        allowed_workspace_ids: ws_ids.iter().map(|s| (*s).to_string()).collect(),
        allowed_harnesses: vec![HarnessKind::Codex],
        allowed_models,
        capabilities,
        expires_at_ms: None,
    }
}

#[test]
fn wo162_redacted_pairing_code_debug_and_error_classification_never_leak_secrets() {
    let raw_secret = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let fake_code = format!("{PAIRING_V2_PREFIX}eyJzZWNyZXQiOiJ{raw_secret}In0");
    let wrapped = RedactedPairingCode::new(fake_code.clone());
    assert_eq!(wrapped.as_str(), fake_code);

    let wrapped_dbg = format!("{wrapped:?}");
    assert_eq!(wrapped_dbg, "RedactedPairingCode(<redacted>)");
    assert!(!wrapped_dbg.contains(raw_secret));
    assert!(!wrapped_dbg.contains(&fake_code));

    let cmd = UiCommand::ConsumePermissionedPairingCode {
        request_id: "req-redact-1".into(),
        code: wrapped,
    };
    let cmd_dbg = format!("{cmd:?}");
    assert!(cmd_dbg.contains("<redacted>"));
    assert!(!cmd_dbg.contains(raw_secret));
    assert!(!cmd_dbg.contains(&fake_code));
    assert_eq!(cmd.kind_name(), "ConsumePermissionedPairingCode");
    assert_eq!(
        UiCommand::CancelPairingAttempt {
            request_id: "req-1".into()
        }
        .kind_name(),
        "CancelPairingAttempt"
    );
    assert_eq!(
        UiCommand::ProbePairedPeer {
            host_id: "wb-1".into()
        }
        .kind_name(),
        "ProbePairedPeer"
    );

    let (code_401, msg_401, uncertain_401) = classify_peer_invite_redeem_error(
        &PeerInviteRedeemError::TrustRejected(
            "中继鉴权失败（HTTP 401）：请检查 Relay Token 是否与服务端一致".into(),
        ),
    );
    assert_eq!(code_401, "relay_auth_failed");
    assert!(msg_401.contains("中继鉴权失败"));
    assert!(!uncertain_401);

    let (code_fp, msg_fp, uncertain_fp) = classify_peer_invite_redeem_error(
        &PeerInviteRedeemError::TrustRejected("sb-pair/1 TLS handshake failed: UnknownIssuer".into()),
    );
    assert_eq!(code_fp, "cert_fingerprint_mismatch");
    assert!(msg_fp.contains("指纹"));
    assert!(!uncertain_fp);

    let (code_pre_hs, msg_pre_hs, uncertain_pre_hs) = classify_peer_invite_redeem_error(
        &PeerInviteRedeemError::PreSendTransport(
            "sb-pair/1 transport failed during handshake: unexpected eof".into(),
        ),
    );
    assert_eq!(code_pre_hs, "handshake_rejected_or_unreachable");
    assert!(msg_pre_hs.contains("邀请可能已失效"));
    assert!(!uncertain_pre_hs);

    let (code_post, msg_post, uncertain_post) = classify_peer_invite_redeem_error(
        &PeerInviteRedeemError::PostSendUnknown("eof after write".into()),
    );
    assert_eq!(code_post, "redeem_outcome_uncertain");
    assert!(msg_post.contains("停止重试"));
    assert!(uncertain_post);

    let (val_digest_code, val_digest_msg) =
        classify_redeem_validation_error(&PeerInviteRedeemValidationError::GrantDigestMismatch);
    assert_eq!(val_digest_code, "grant_digest_mismatch");
    assert!(val_digest_msg.contains("授权摘要"));

    let (val_expired_code, val_expired_msg) = classify_redeem_validation_error(
        &PeerInviteRedeemValidationError::RemoteRejected {
            error_code: "invite_expired".into(),
            message: "expired".into(),
        },
    );
    assert_eq!(val_expired_code, "invite_expired");
    assert!(val_expired_msg.contains("已过期"));
}

#[test]
fn wo162_validate_redeem_response_strict_identity_digest_and_issuer_fp_binding() {
    let issuer = HostIdentity::generate_ephemeral().expect("issuer identity");
    let consumer = HostIdentity::generate_ephemeral().expect("consumer identity");
    let draft = sample_grant_draft(&["sws-a"], PeerCapabilities::read_only());
    let invite = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-val-1".into(),
        secret: generate_pairing_v2_secret_hex().expect("secret"),
        issuer_host_id: issuer.host_id().to_string(),
        issuer_display_name: "Host-Alpha".into(),
        issuer_fp: issuer.cert_sha256().to_string(),
        endpoints: vec!["127.0.0.1:41234".into()],
        relay_url: None,
        expires_at_ms: unix_epoch_ms() + 120_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };

    let ok_resp = PeerInviteRedeemResponse::ok(
        invite.invite_id.clone(),
        consumer.host_id().to_string(),
        consumer.cert_sha256().to_string(),
        2,
        invite.grant_digest.clone(),
        issuer.host_id().to_string(),
        "Host-Alpha-Live".into(),
    );

    let validated = validate_peer_invite_redeem_response(
        &invite,
        &ok_resp,
        consumer.host_id(),
        consumer.cert_sha256(),
    )
    .expect("valid response must pass strict validation");
    assert_eq!(validated.issuer_host_id, issuer.host_id());
    assert_eq!(validated.issuer_name, "Host-Alpha-Live");
    // CRITICAL: issuer_fp MUST be host A's pinned cert fp, NEVER consumer B's echoed peer_cert_fp!
    assert_eq!(validated.issuer_fp, issuer.cert_sha256());
    assert_ne!(validated.issuer_fp, consumer.cert_sha256());
    assert_eq!(validated.peer_cert_fp, consumer.cert_sha256());
    assert_eq!(validated.grant_version, 2);

    // Reject ok == false
    let err_resp = PeerInviteRedeemResponse::err("invite_already_redeemed", "already used");
    assert!(matches!(
        validate_peer_invite_redeem_response(
            &invite,
            &err_resp,
            consumer.host_id(),
            consumer.cert_sha256()
        ),
        Err(PeerInviteRedeemValidationError::RemoteRejected { ref error_code, .. })
            if error_code == "invite_already_redeemed"
    ));

    // Reject mismatched grant_digest
    let mut bad_digest = ok_resp.clone();
    bad_digest.grant_digest = Some("f".repeat(64));
    assert_eq!(
        validate_peer_invite_redeem_response(
            &invite,
            &bad_digest,
            consumer.host_id(),
            consumer.cert_sha256()
        ),
        Err(PeerInviteRedeemValidationError::GrantDigestMismatch)
    );

    // Reject missing/non-positive grant_version
    let mut bad_ver = ok_resp.clone();
    bad_ver.grant_version = Some(0);
    assert_eq!(
        validate_peer_invite_redeem_response(
            &invite,
            &bad_ver,
            consumer.host_id(),
            consumer.cert_sha256()
        ),
        Err(PeerInviteRedeemValidationError::InvalidGrantVersion)
    );

    // Reject mismatched peer_cert_fp, peer_host_id, issuer_host_id, invite_id
    let mut bad_peer_fp = ok_resp.clone();
    bad_peer_fp.peer_cert_fp = Some("a".repeat(64));
    assert!(matches!(
        validate_peer_invite_redeem_response(
            &invite,
            &bad_peer_fp,
            consumer.host_id(),
            consumer.cert_sha256()
        ),
        Err(PeerInviteRedeemValidationError::IdentityMismatch(_))
    ));

    let mut bad_issuer = ok_resp.clone();
    bad_issuer.issuer_host_id = Some("wb-9999999999999999".into());
    assert!(matches!(
        validate_peer_invite_redeem_response(
            &invite,
            &bad_issuer,
            consumer.host_id(),
            consumer.cert_sha256()
        ),
        Err(PeerInviteRedeemValidationError::IdentityMismatch(_))
    ));

    let mut bad_invite = ok_resp.clone();
    bad_invite.invite_id = Some("inv-other".into());
    assert!(matches!(
        validate_peer_invite_redeem_response(
            &invite,
            &bad_invite,
            consumer.host_id(),
            consumer.cert_sha256()
        ),
        Err(PeerInviteRedeemValidationError::IdentityMismatch(_))
    ));
}

#[test]
fn wo162_upsert_enrolled_peer_and_mutual_redeem_preserve_endpoints_and_trust() {
    let dir = wo162_temp_dir("store-guards");
    let mut db = WorkbenchDb::open_in_memory().expect("open in-memory db");
    let local = HostIdentity::generate_ephemeral().expect("local");
    let remote_a = HostIdentity::generate_ephemeral().expect("remote_a");
    let remote_b = HostIdentity::generate_ephemeral().expect("remote_b");
    let now = 1_770_000_000_000_i64;

    // 1. Self-pairing rejected (both by host_id and by cert_sha256).
    let self_rec = PairedPeerRecord {
        host_id: local.host_id().to_string(),
        display_name: "Self".into(),
        cert_sha256: local.cert_sha256().to_string(),
        endpoints: vec!["100.64.0.1:41234".into()],
        relay_url: None,
        paired_at_ms: now,
        revoked: false,
        updated_at_ms: now,
    };
    assert!(
        db.upsert_enrolled_peer(local.host_id(), local.cert_sha256(), &self_rec)
            .unwrap_err()
            .to_string()
            .contains("self_pairing_forbidden")
    );

    // 2. Initial outbound enrollment inserts cleanly.
    let rec_a = PairedPeerRecord {
        host_id: remote_a.host_id().to_string(),
        display_name: "Host-A".into(),
        cert_sha256: remote_a.cert_sha256().to_string(),
        endpoints: vec!["100.64.0.10:41234".into()],
        relay_url: Some("wss://relay.example.com".into()),
        paired_at_ms: now,
        revoked: false,
        updated_at_ms: now,
    };
    let saved_a = db
        .upsert_enrolled_peer(local.host_id(), local.cert_sha256(), &rec_a)
        .expect("insert remote A");
    assert_eq!(saved_a.paired_at_ms, now);
    assert_eq!(saved_a.endpoints, vec!["100.64.0.10:41234".to_string()]);

    // 3. Same host_id with a different fingerprint MUST be rejected.
    let mut fp_mismatch = rec_a.clone();
    fp_mismatch.cert_sha256 = remote_b.cert_sha256().to_string();
    assert!(
        db.upsert_enrolled_peer(local.host_id(), local.cert_sha256(), &fp_mismatch)
            .unwrap_err()
            .to_string()
            .contains("peer_fingerprint_mismatch")
    );

    // 4. Different host_id reusing remote_a's fingerprint MUST be rejected.
    let fp_conflict = PairedPeerRecord {
        host_id: remote_b.host_id().to_string(),
        display_name: "Imposter-B".into(),
        cert_sha256: remote_a.cert_sha256().to_string(),
        endpoints: vec!["100.64.0.11:41234".into()],
        relay_url: None,
        paired_at_ms: now + 10,
        revoked: false,
        updated_at_ms: now + 10,
    };
    assert!(
        db.upsert_enrolled_peer(local.host_id(), local.cert_sha256(), &fp_conflict)
            .unwrap_err()
            .to_string()
            .contains("peer_fingerprint_conflict")
    );

    // 5. Same host_id + same fingerprint + active updates name & endpoints while preserving paired_at_ms.
    let mut refreshed_a = rec_a.clone();
    refreshed_a.display_name = "Host-A-Renamed".into();
    refreshed_a.endpoints = vec!["100.64.0.12:41234".into()];
    refreshed_a.paired_at_ms = now + 5_000;
    refreshed_a.updated_at_ms = now + 5_000;
    let updated_a = db
        .upsert_enrolled_peer(local.host_id(), local.cert_sha256(), &refreshed_a)
        .expect("update active peer");
    assert_eq!(updated_a.display_name, "Host-A-Renamed");
    assert_eq!(updated_a.paired_at_ms, now);
    assert_eq!(updated_a.endpoints, vec!["100.64.0.12:41234".to_string()]);

    // 6. Mutual desktop-to-desktop invite redemption: when remote_a redeems local's invite with
    //    empty `peer_endpoints`/`peer_relay_url`, local MUST preserve remote_a's saved dial info!
    let ws_dir = dir.join("shared-local");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let proj = db
        .open_or_create_project(&ws_dir.to_string_lossy(), now)
        .expect("create project");
    let _sw = db
        .upsert_shared_workspace(&proj.id, Some("sws-local-1"), true, now)
        .expect("share ws");
    let draft = sample_grant_draft(&["sws-local-1"], PeerCapabilities::read_only());
    let secret = generate_pairing_v2_secret_hex().expect("secret");
    db.create_peer_invite(
        &CreatePeerInviteParams {
            invite_id: "inv-mutual-1".into(),
            secret_hash: hash_pairing_secret_hex(&secret),
            issuer_host_id: local.host_id().to_string(),
            issuer_fp: local.cert_sha256().to_string(),
            draft: draft.clone(),
            grant_digest: draft.digest_hex(),
            expires_at_ms: now + 600_000,
        },
        now,
    )
    .expect("create invite");

    let _grant = db
        .redeem_peer_invite_tx(
            &RedeemPeerInviteParams {
                invite_id: "inv-mutual-1".into(),
                secret,
                grant_digest: draft.digest_hex(),
                peer_host_id: remote_a.host_id().to_string(),
                peer_display_name: "Host-A-Inbound".into(),
                peer_fp: remote_a.cert_sha256().to_string(),
                peer_endpoints: Vec::new(),
                peer_relay_url: None,
            },
            now + 6_000,
        )
        .expect("mutual redeem succeeds");

    let preserved_a = db
        .get_paired_peer(remote_a.host_id())
        .expect("query peer A")
        .expect("peer A exists");
    assert_eq!(
        preserved_a.endpoints,
        vec!["100.64.0.12:41234".to_string()],
        "mutual inbound redemption with empty peer_endpoints must preserve existing dial endpoints"
    );
    assert_eq!(
        preserved_a.relay_url.as_deref(),
        Some("wss://relay.example.com"),
        "mutual inbound redemption with None peer_relay_url must preserve existing relay_url"
    );

    // 7. Locally revoked peer MUST NOT be auto-revived by outbound enrollment.
    assert!(
        db.set_paired_peer_revoked(remote_a.host_id(), true, now + 7_000)
            .unwrap()
    );
    assert!(
        db.upsert_enrolled_peer(local.host_id(), local.cert_sha256(), &rec_a)
            .unwrap_err()
            .to_string()
            .contains("peer_revoked")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo162_desktop_p4dpair2_e2e_consume_persist_transport_and_online_probe_with_list_threads() {
    let dir = wo162_temp_dir("e2e-full");
    let (host_a, host_a_id, host_a_fp, listen_a) = spawn_peer_server_node(&dir, "host-a");
    let (host_b, host_b_id, host_b_fp) = spawn_desktop_consumer_node(&dir, "host-b");
    let _proj_id = open_and_share_ws(&host_a, &dir.join("repo-a"), "sws-wo162-1");

    let draft = sample_grant_draft(&["sws-wo162-1"], PeerCapabilities::read_only());
    host_a
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft,
            ttl_ms: Some(120_000),
            endpoints_override: Some(vec![listen_a.to_string()]),
            relay_url_override: Some(None),
        })
        .unwrap();
    let (invite_id, code_v2) = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingCodeGenerated {
            invite_id, code, ..
        } => Some((invite_id, code)),
        _ => None,
    });

    // Desktop B consumes the p4dpair2 code asynchronously (no server started on B).
    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-e2e-1".into(),
            code: RedactedPairingCode::new(code_v2.clone()),
        })
        .unwrap();

    let mut saw_paired = None;
    let mut saw_transport = None;
    let mut saw_finished = None;
    let mut saw_caps = None;
    let mut saw_threads = None;
    let mut saw_online = false;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && !(saw_paired.is_some()
            && saw_transport.is_some()
            && saw_finished.is_some()
            && saw_caps.is_some()
            && saw_threads.is_some()
            && saw_online)
    {
        if let Some(seq) = host_b.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_a_id => {
                    saw_paired = Some(peer);
                }
                CoreEvent::PeerTransportUpdated { host_id, transport }
                    if host_id == host_a_id =>
                {
                    saw_transport = Some(transport);
                }
                CoreEvent::PermissionedPairingFinished {
                    request_id,
                    invite_id: ev_inv,
                    outcome,
                    ..
                } if request_id == "req-e2e-1" => {
                    assert_eq!(ev_inv.as_deref(), Some(invite_id.as_str()));
                    saw_finished = Some(outcome);
                }
                CoreEvent::RemoteCapabilitiesLoaded {
                    capabilities: caps, ..
                } if caps.host_id == host_a_id => {
                    saw_caps = Some(caps);
                }
                CoreEvent::RemoteHostThreadsLoaded(page) if page.host_id == host_a_id => {
                    saw_threads = Some(page);
                }
                CoreEvent::PeerHostStatusUpdated {
                    host_id,
                    status,
                    last_error,
                } if host_id == host_a_id && status == PeerConnectionStatus::Online => {
                    assert!(last_error.is_none());
                    saw_online = true;
                }
                _ => {}
            }
        }
    }

    let paired = saw_paired.expect("B must emit PeerPaired for A");
    assert_eq!(paired.cert_sha256, host_a_fp, "B must pin A's cert fp, not B's");
    assert_ne!(paired.cert_sha256, host_b_fp);
    assert_eq!(
        saw_transport,
        Some(PeerTransportKind::Direct),
        "PeerTransportUpdated must be emitted (no double-setter swallow)"
    );
    assert!(matches!(
        saw_finished,
        Some(PermissionedPairingOutcome::Succeeded { grant_version: 1, .. })
    ));
    let caps = saw_caps.expect("probe must emit RemoteCapabilitiesLoaded");
    assert!(caps.capabilities.allow_list_threads);
    let threads_page = saw_threads.expect("probe must load head threads page when ListThreads allowed");
    assert_eq!(
        threads_page
            .shared_workspaces
            .as_ref()
            .map(|w| w.len()),
        Some(1)
    );
    assert!(saw_online, "probe must emit PeerHostStatusUpdated::Online");

    // Unidirectional grant invariant: B must NOT automatically grant A inbound access to B.
    host_b.try_send(UiCommand::ListPeerGrants).unwrap();
    let b_grants = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantsLoaded { grants } => Some(grants),
        _ => None,
    });
    assert!(
        b_grants.is_empty(),
        "consuming A's invite on B must never auto-create inbound grant for A on B"
    );

    // Host A must have paired B and created an inbound grant for B.
    let a_paired = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_b_id => Some(peer),
        _ => None,
    });
    assert_eq!(a_paired.cert_sha256, host_b_fp);

    // Replaying the exact same single-use p4dpair2 code MUST fail cleanly.
    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-e2e-replay".into(),
            code: RedactedPairingCode::new(code_v2),
        })
        .unwrap();
    let replay_outcome = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingFinished {
            request_id,
            outcome,
            ..
        } if request_id == "req-e2e-replay" => Some(outcome),
        _ => None,
    });
    assert!(
        matches!(replay_outcome, PermissionedPairingOutcome::Failed { .. }),
        "replaying redeemed invite must fail, got {replay_outcome:?}"
    );

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo162_desktop_p4dpair2_online_probe_succeeds_without_list_threads_permission() {
    let dir = wo162_temp_dir("no-list-threads");
    let (host_a, host_a_id, _, listen_a) = spawn_peer_server_node(&dir, "host-a");
    let (host_b, _, _) = spawn_desktop_consumer_node(&dir, "host-b");
    let _proj_id = open_and_share_ws(&host_a, &dir.join("repo-a"), "sws-no-lt");

    // Grant intentionally disables `allow_list_threads` while keeping `allow_read_files`.
    let mut caps = PeerCapabilities::none();
    caps.allow_read_files = true;
    let draft = sample_grant_draft(&["sws-no-lt"], caps);
    host_a
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft,
            ttl_ms: Some(120_000),
            endpoints_override: Some(vec![listen_a.to_string()]),
            relay_url_override: Some(None),
        })
        .unwrap();
    let code_v2 = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingCodeGenerated { code, .. } => Some(code),
        _ => None,
    });

    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-nolt-1".into(),
            code: RedactedPairingCode::new(code_v2),
        })
        .unwrap();

    let mut saw_caps = false;
    let mut saw_online = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !(saw_caps && saw_online) {
        if let Some(seq) = host_b.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemoteCapabilitiesLoaded {
                    capabilities: c, ..
                } if c.host_id == host_a_id => {
                    assert!(!c.capabilities.allow_list_threads);
                    assert!(c.capabilities.allow_read_files);
                    saw_caps = true;
                }
                CoreEvent::PeerHostStatusUpdated {
                    host_id,
                    status,
                    last_error,
                } if host_id == host_a_id => {
                    assert_ne!(
                        status,
                        PeerConnectionStatus::Offline,
                        "host without ListThreads must NEVER be marked Offline: {last_error:?}"
                    );
                    if status == PeerConnectionStatus::Online {
                        assert!(last_error.is_none());
                        saw_online = true;
                    }
                }
                CoreEvent::Error { operation, message } => {
                    panic!("unexpected CoreEvent::Error({operation}): {message}");
                }
                _ => {}
            }
        }
    }
    assert!(saw_caps && saw_online);

    // Explicit Settings refresh (`ProbePairedPeer`) MUST also keep host Online.
    host_b
        .try_send(UiCommand::ProbePairedPeer {
            host_id: host_a_id.clone(),
        })
        .unwrap();
    let probe_status = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerHostStatusUpdated {
            host_id,
            status,
            last_error,
        } if host_id == host_a_id => Some((status, last_error)),
        _ => None,
    });
    assert_eq!(probe_status, (PeerConnectionStatus::Online, None));

    // Sidebar auto-refresh (`LoadRemoteHostThreads`) MUST detect `allow_list_threads` permission
    // denial on an otherwise healthy host and keep it Online instead of emitting Offline error!
    host_b
        .try_send(UiCommand::LoadRemoteHostThreads {
            host_id: host_a_id.clone(),
            shared_workspace_id: None,
            search: None,
            cursor: None,
            limit: 20,
        })
        .unwrap();
    let refresh_status = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerHostStatusUpdated {
            host_id,
            status,
            last_error,
        } if host_id == host_a_id => Some((status, last_error)),
        CoreEvent::Error { operation, message } if operation.contains(&host_a_id) => {
            panic!("LoadRemoteHostThreads must not report Offline for missing ListThreads: {message}");
        }
        _ => None,
    });
    assert_eq!(refresh_status, (PeerConnectionStatus::Online, None));

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo162_consume_v2_preflight_rejects_expired_self_missing_addr_and_keeps_v1_compat() {
    let dir = wo162_temp_dir("preflight-v1");
    let (host_a, host_a_id, _, listen_a) = spawn_peer_server_node(&dir, "host-a");
    let (host_b, host_b_id, host_b_fp) = spawn_desktop_consumer_node(&dir, "host-b");
    let _proj_id = open_and_share_ws(&host_a, &dir.join("repo-a"), "sws-pf");
    let draft = sample_grant_draft(&["sws-pf"], PeerCapabilities::read_only());

    // 1. Expired v2 code rejected before network.
    let expired_payload = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-expired".into(),
        secret: generate_pairing_v2_secret_hex().expect("secret"),
        issuer_host_id: host_a_id.clone(),
        issuer_display_name: "Host-A".into(),
        issuer_fp: "a".repeat(64),
        endpoints: vec![listen_a.to_string()],
        relay_url: None,
        expires_at_ms: 1_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };
    let expired_code = encode_pairing_v2_code(&expired_payload).unwrap();
    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-expired".into(),
            code: RedactedPairingCode::new(expired_code),
        })
        .unwrap();
    let expired_res = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingFinished {
            request_id,
            outcome,
            ..
        } if request_id == "req-expired" => Some(outcome),
        _ => None,
    });
    assert!(matches!(
        expired_res,
        PermissionedPairingOutcome::Failed { ref error_code, .. } if error_code == "invite_expired"
    ));

    // 2. Self-pairing v2 code rejected before network.
    let self_payload = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-self".into(),
        secret: generate_pairing_v2_secret_hex().expect("secret"),
        issuer_host_id: host_b_id.clone(),
        issuer_display_name: "Host-B".into(),
        issuer_fp: host_b_fp.clone(),
        endpoints: vec!["127.0.0.1:41234".into()],
        relay_url: None,
        expires_at_ms: unix_epoch_ms() + 120_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };
    let self_code = encode_pairing_v2_code(&self_payload).unwrap();
    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-self".into(),
            code: RedactedPairingCode::new(self_code),
        })
        .unwrap();
    let self_res = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingFinished {
            request_id,
            outcome,
            ..
        } if request_id == "req-self" => Some(outcome),
        _ => None,
    });
    assert!(matches!(
        self_res,
        PermissionedPairingOutcome::Failed { ref error_code, .. }
            if error_code == "self_pairing_forbidden"
    ));

    // 3. Missing endpoints & relay_url rejected before network.
    let no_addr_payload = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-noaddr".into(),
        secret: generate_pairing_v2_secret_hex().expect("secret"),
        issuer_host_id: host_a_id.clone(),
        issuer_display_name: "Host-A".into(),
        issuer_fp: "b".repeat(64),
        endpoints: Vec::new(),
        relay_url: None,
        expires_at_ms: unix_epoch_ms() + 120_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };
    let no_addr_code = encode_pairing_v2_code(&no_addr_payload).unwrap();
    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-noaddr".into(),
            code: RedactedPairingCode::new(no_addr_code),
        })
        .unwrap();
    let no_addr_res = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingFinished {
            request_id,
            outcome,
            ..
        } if request_id == "req-noaddr" => Some(outcome),
        _ => None,
    });
    assert!(matches!(
        no_addr_res,
        PermissionedPairingOutcome::Failed { ref error_code, .. }
            if error_code == "no_reachable_address"
    ));

    // 4. Legacy sbpair2:/wbpair2: prefixes decode cleanly through the same v2 consumer.
    host_a
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft,
            ttl_ms: Some(120_000),
            endpoints_override: Some(vec![listen_a.to_string()]),
            relay_url_override: Some(None),
        })
        .unwrap();
    let real_v2 = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingCodeGenerated { code, .. } => Some(code),
        _ => None,
    });
    let sb_v2 = format!(
        "{LEGACY_SB_PAIRING_V2_PREFIX}{}",
        real_v2.strip_prefix(PAIRING_V2_PREFIX).unwrap()
    );
    let wb_v2 = format!(
        "{LEGACY_PAIRING_V2_PREFIX}{}",
        real_v2.strip_prefix(PAIRING_V2_PREFIX).unwrap()
    );
    assert_eq!(
        decode_pairing_v2_code(&sb_v2).unwrap(),
        decode_pairing_v2_code(&wb_v2).unwrap()
    );

    // 5. Legacy v1 pairing (`ConsumePairingCode`) remains 100% compatible.
    host_a
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A-V1".into(),
            endpoints: vec![listen_a.to_string()],
            relay_url: None,
            ttl_ms: Some(120_000),
        })
        .unwrap();
    let v1_code = recv_matching(&host_a, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });
    host_b
        .try_send(UiCommand::ConsumePairingCode { code: v1_code })
        .unwrap();
    let v1_peer = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == host_a_id => Some(peer),
        _ => None,
    });
    assert_eq!(v1_peer.display_name, "Host-A-V1");

    host_a.shutdown_sync();
    host_b.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo162_pre_send_fallback_vs_post_send_no_retry_and_cancel_attempt() {
    let dir = wo162_temp_dir("postsend-cancel");
    let issuer = HostIdentity::generate_ephemeral().expect("issuer");
    let consumer = HostIdentity::generate_ephemeral().expect("consumer");
    let draft = sample_grant_draft(&["sws-ps"], PeerCapabilities::read_only());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio test rt");

    // 1. Post-send drop on endpoint 1 MUST return PostSendUnknown and MUST NOT dial endpoint 2.
    let ep2_accepts = Arc::new(AtomicUsize::new(0));
    let ep2_accepts_srv = Arc::clone(&ep2_accepts);
    let request_sent_flag = Arc::new(AtomicBool::new(false));
    let (post_send_err, ep2_count) = rt.block_on(async {
        let ep1_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep1_addr = ep1_listener.local_addr().unwrap();
        let ep2_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ep2_addr = ep2_listener.local_addr().unwrap();

        let srv_cfg = Arc::new(build_pair_enrollment_server_config(&issuer).unwrap());
        let acceptor = TlsAcceptor::from(srv_cfg);
        let ep1_task = tokio::spawn(async move {
            if let Ok((stream, _)) = ep1_listener.accept().await
                && let Ok(mut tls) = acceptor.accept(stream).await
            {
                // Read the client's redemption frame length + body, then drop immediately without replying.
                let mut len_buf = [0u8; 4];
                if tls.read_exact(&mut len_buf).await.is_ok() {
                    let len = u32::from_be_bytes(len_buf) as usize;
                    let mut body = vec![0u8; len.min(16 * 1024)];
                    let _ = tls.read_exact(&mut body).await;
                }
                drop(tls);
            }
        });

        let ep2_task = tokio::spawn(async move {
            if let Ok((_stream, _)) = ep2_listener.accept().await {
                ep2_accepts_srv.fetch_add(1, Ordering::SeqCst);
            }
        });

        let invite = PairingV2Payload {
            version: PAIRING_V2_VERSION,
            invite_id: "inv-postsend".into(),
            secret: generate_pairing_v2_secret_hex().unwrap(),
            issuer_host_id: issuer.host_id().to_string(),
            issuer_display_name: "Issuer".into(),
            issuer_fp: issuer.cert_sha256().to_string(),
            endpoints: vec![ep1_addr.to_string(), ep2_addr.to_string()],
            relay_url: None,
            expires_at_ms: unix_epoch_ms() + 120_000,
            summary: PairingV2Summary::from_draft(&draft),
            grant_digest: draft.digest_hex(),
        };

        let res = redeem_peer_invite_over_tls_detailed(
            &consumer,
            &invite,
            "Desktop-B",
            &RelayTlsConfig::SystemRoots,
            None,
            false,
            Some(request_sent_flag.as_ref()),
        )
        .await;

        ep1_task.abort();
        ep2_task.abort();
        (res, ep2_accepts.load(Ordering::SeqCst))
    });

    assert!(
        request_sent_flag.load(Ordering::Acquire),
        "request_sent must flip to true before writing frame"
    );
    assert!(
        matches!(post_send_err, Err(PeerInviteRedeemError::PostSendUnknown(_))),
        "drop after request write must classify as PostSendUnknown, got {post_send_err:?}"
    );
    assert_eq!(
        ep2_count, 0,
        "PostSendUnknown MUST NOT fall back and blindly retry on endpoint 2"
    );

    // 1b. Pre-send failure (unreachable closed endpoint 1) MUST fall back to live endpoint 2 and succeed.
    let (host_fallback, host_fb_id, _, listen_fb) = spawn_peer_server_node(&dir, "host-fb");
    let _fb_proj = open_and_share_ws(&host_fallback, &dir.join("repo-fb"), "sws-fb");
    let fb_draft = sample_grant_draft(&["sws-fb"], PeerCapabilities::read_only());
    let closed_port = {
        let tmp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        tmp.local_addr().unwrap()
    };
    host_fallback
        .try_send(UiCommand::GeneratePermissionedPairingCode {
            draft: fb_draft,
            ttl_ms: Some(120_000),
            endpoints_override: Some(vec![closed_port.to_string(), listen_fb.to_string()]),
            relay_url_override: Some(None),
        })
        .unwrap();
    let fb_code = recv_matching(&host_fallback, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingCodeGenerated { code, .. } => Some(code),
        _ => None,
    });
    let fb_payload = decode_pairing_v2_code(&fb_code).unwrap();
    let (fb_resp, fb_transport) = rt
        .block_on(redeem_peer_invite_over_tls_detailed(
            &consumer,
            &fb_payload,
            "Desktop-B",
            &RelayTlsConfig::SystemRoots,
            None,
            false,
            None,
        ))
        .expect("pre-send connect refusal on endpoint 1 must fall back to endpoint 2");
    assert!(fb_resp.ok);
    assert_eq!(fb_resp.issuer_host_id.as_deref(), Some(host_fb_id.as_str()));
    assert_eq!(fb_transport, PeerTransportKind::Direct);
    host_fallback.shutdown_sync();

    // 2. Concurrent dedup + pre-send cancellation via CoreRuntime (`CancelPairingAttempt`).
    let stall_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    stall_listener.set_nonblocking(true).unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    let stall_stop = Arc::new(AtomicBool::new(false));
    let stall_stop_bg = Arc::clone(&stall_stop);
    let stall_accepted = Arc::new(AtomicBool::new(false));
    let stall_accepted_bg = Arc::clone(&stall_accepted);
    let stall_thread = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !stall_stop_bg.load(Ordering::Acquire) {
            match stall_listener.accept() {
                Ok((stream, _)) => {
                    stall_accepted_bg.store(true, Ordering::Release);
                    held.push(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        drop(held);
    });

    let (host_b, _, _) = spawn_desktop_consumer_node(&dir, "consumer-cancel");
    let stall_invite = PairingV2Payload {
        version: PAIRING_V2_VERSION,
        invite_id: "inv-stall-1".into(),
        secret: generate_pairing_v2_secret_hex().unwrap(),
        issuer_host_id: issuer.host_id().to_string(),
        issuer_display_name: "Stalled-Host".into(),
        issuer_fp: issuer.cert_sha256().to_string(),
        endpoints: vec![stall_addr.to_string()],
        relay_url: None,
        expires_at_ms: unix_epoch_ms() + 120_000,
        summary: PairingV2Summary::from_draft(&draft),
        grant_digest: draft.digest_hex(),
    };
    let stall_code = encode_pairing_v2_code(&stall_invite).unwrap();

    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-stall-1".into(),
            code: RedactedPairingCode::new(stall_code.clone()),
        })
        .unwrap();

    // Immediate duplicate submission for the same (issuer_host_id, invite_id) MUST be dedup-rejected.
    host_b
        .try_send(UiCommand::ConsumePermissionedPairingCode {
            request_id: "req-stall-dup".into(),
            code: RedactedPairingCode::new(stall_code),
        })
        .unwrap();
    let dup_outcome = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingFinished {
            request_id,
            outcome,
            ..
        } if request_id == "req-stall-dup" => Some(outcome),
        _ => None,
    });
    assert!(matches!(
        dup_outcome,
        PermissionedPairingOutcome::Failed { ref error_code, .. }
            if error_code == "duplicate_in_flight"
    ));

    // Wait briefly until the stalled TCP listener accepts the connection so TLS handshake is actively stalled pre-send.
    let wait_accept_deadline = Instant::now() + Duration::from_secs(2);
    while !stall_accepted.load(Ordering::Acquire) && Instant::now() < wait_accept_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }

    // Cancel the stalled attempt before any request frame was transmitted.
    host_b
        .try_send(UiCommand::CancelPairingAttempt {
            request_id: "req-stall-1".into(),
        })
        .unwrap();
    let cancel_outcome = recv_matching(&host_b, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PermissionedPairingFinished {
            request_id,
            outcome,
            ..
        } if request_id == "req-stall-1" => Some(outcome),
        _ => None,
    });
    assert!(matches!(
        cancel_outcome,
        PermissionedPairingOutcome::Cancelled {
            request_already_sent: false,
            ..
        }
    ));

    stall_stop.store(true, Ordering::Release);
    host_b.shutdown_sync();
    let _ = stall_thread.join();
    let _ = std::fs::remove_dir_all(&dir);
}
