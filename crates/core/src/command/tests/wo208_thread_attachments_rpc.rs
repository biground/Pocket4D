use std::collections::BTreeMap;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};

use super::super::*;
use crate::model::{
    HarnessKind, SubmitOrigin, attachments_dir_for_db_path, build_thread_attachment_virtual_path,
    ingest_image_bytes, sha256_hex,
};
use crate::peer::{
    HostIdentity, LivePeerTrustStore, PeerCapabilities, PeerGrantDraft, PeerMtlsConnector,
    PeerRpcClient, RemoteReadFileBytesParams, TrustedPeer,
};
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO208_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo208_temp_dir(tag: &str) -> PathBuf {
    let seq = WO208_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo208-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo208 temp dir");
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

struct PeerNode {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    identity_dir: PathBuf,
    db_path: PathBuf,
}

fn spawn_peer_node(dir: &Path, name: &str) -> PeerNode {
    let node_dir = dir.join(name);
    std::fs::create_dir_all(&node_dir).expect("create node dir");
    let identity_dir = node_dir.join("peer_identity");
    let db_path = node_dir.join(format!("{name}.sqlite"));
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file(db_path.clone(), cfg);
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    PeerNode {
        handle,
        host_id,
        listen_addr,
        identity_dir,
        db_path,
    }
}

fn mutually_pair(a: &PeerNode, b: &PeerNode) {
    a.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host".to_string(),
            endpoints: vec![a.listen_addr.to_string()],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_a = recv_matching(&a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });

    b.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Mobile".to_string(),
            endpoints: vec![b.listen_addr.to_string()],
            relay_url: None,
            ttl_ms: None,
        })
        .unwrap();
    let code_b = recv_matching(&b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PairingCodeGenerated(issued) => Some(issued.code),
        _ => None,
    });

    a.handle
        .try_send(UiCommand::ConsumePairingCode { code: code_b })
        .unwrap();
    recv_matching(&a.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == b.host_id => Some(()),
        _ => None,
    });

    b.handle
        .try_send(UiCommand::ConsumePairingCode { code: code_a })
        .unwrap();
    recv_matching(&b.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerPaired { peer, .. } if peer.host_id == a.host_id => Some(()),
        _ => None,
    });
}

fn set_peer_grant(
    host: &PeerNode,
    peer_id: &str,
    expected_version: i64,
    ws_ids: &[&str],
    capabilities: PeerCapabilities,
) {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".into()]);
    host.handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version,
            draft: PeerGrantDraft {
                allow_all_workspaces: false,
                allowed_workspace_ids: ws_ids.iter().map(|s| (*s).to_string()).collect(),
                allowed_harnesses: vec![HarnessKind::Codex],
                allowed_models,
                capabilities,
                expires_at_ms: None,
            },
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantUpdated { grant } if grant.peer_id == peer_id => Some(()),
        _ => None,
    });
}

fn make_test_png(seed: u8, width: u32, height: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([
            seed.wrapping_add((x % 251) as u8),
            seed.wrapping_mul(3).wrapping_add((y % 251) as u8),
            ((x ^ y) % 255) as u8,
            255,
        ])
    });
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
        .expect("encode test png");
    buf
}

#[test]
fn wo208_read_file_bytes_serves_authorized_thread_attachments_and_rejects_traversal_and_cross_thread() {
    let dir = wo208_temp_dir("rpc");
    let host = spawn_peer_node(&dir, "host");
    let mobile = spawn_peer_node(&dir, "mobile");

    mutually_pair(&host, &mobile);

    // Workspace 1 (granted to mobile) and Workspace 2 (NOT granted to mobile).
    let ws1_dir = dir.join("workspace-1");
    let ws2_dir = dir.join("workspace-2");
    std::fs::create_dir_all(&ws1_dir).unwrap();
    std::fs::create_dir_all(&ws2_dir).unwrap();

    host.handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws1_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let project1 = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });
    host.handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project1.clone(),
            shared_workspace_id: Some("sws-1".into()),
            enabled: true,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.shared_workspace_id == "sws-1" =>
        {
            Some(())
        }
        _ => None,
    });

    // Create two threads in workspace 1 so we can test cross-thread isolation even within the SAME workspace.
    host.handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project1.clone(),
            title: "Thread A".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    let thread_a = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
        _ => None,
    });

    host.handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project1.clone(),
            title: "Thread B".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    let thread_b = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
        _ => None,
    });

    // Ingest distinct PNG attachments into host attachments_dir (outside ws1_dir) and record
    // att_a on thread_a, att_b on thread_b, plus an unrecorded orphan file inside attachments_dir.
    let attachments_dir = attachments_dir_for_db_path(&host.db_path);
    let png_a = make_test_png(17, 320, 200);
    let png_b = make_test_png(99, 280, 180);
    let att_a = ingest_image_bytes(&attachments_dir, &png_a, Some("image/png"), Some("a.png"), 1_700_000_001_000)
        .expect("ingest att_a");
    let att_b = ingest_image_bytes(&attachments_dir, &png_b, Some("image/png"), Some("b.png"), 1_700_000_002_000)
        .expect("ingest att_b");
    let orphan_path = attachments_dir.join("orphan-secret.png");
    std::fs::write(&orphan_path, &png_b).expect("write orphan file");

    {
        let mut db = WorkbenchDb::open(&host.db_path).expect("open host db");
        db.submit_prompt_with_attachments(
            &project1,
            Some(&thread_a),
            "here is image A",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            &SubmitOrigin::User {
                draft_key: thread_a.clone(),
                draft_version: 0,
            },
            &[],
            &[],
            std::slice::from_ref(&att_a),
            unix_epoch_ms(),
        )
        .expect("submit image A");
        db.submit_prompt_with_attachments(
            &project1,
            Some(&thread_b),
            "here is image B",
            HarnessKind::Codex,
            Some("gpt-5.4"),
            None,
            &SubmitOrigin::User {
                draft_key: thread_b.clone(),
                draft_version: 0,
            },
            &[],
            &[],
            std::slice::from_ref(&att_b),
            unix_epoch_ms(),
        )
        .expect("submit image B");
    }

    // Grant mobile ONLY ReadThread + ListThreads (NO ReadFiles!) to verify thread image attachments
    // are authorized via ReadThread + authorize_peer_thread without exposing workspace files.
    let mut read_thread_only = PeerCapabilities::default();
    read_thread_only.allow_list_threads = true;
    read_thread_only.allow_read_thread = true;
    read_thread_only.allow_read_files = false;
    set_peer_grant(&host, &mobile.host_id, 0, &["sws-1"], read_thread_only);

    let mobile_identity = HostIdentity::load_or_generate(&mobile.identity_dir).unwrap();
    let host_identity = HostIdentity::load_or_generate(&host.identity_dir).unwrap();
    let trust = Arc::new(LivePeerTrustStore::new());
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: "Host".to_string(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = PeerMtlsConnector::new(mobile_identity, trust);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let client = PeerRpcClient::connect_tcp(
            &connector,
            &host.host_id,
            &host.listen_addr.to_string(),
        )
        .await
        .expect("connect peer tcp");

        // 1. Authorized read of thread_a's original image attachment succeeds.
        let orig_virtual = build_thread_attachment_virtual_path(&thread_a, &att_a.rel_path).unwrap();
        let resp_orig = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: "sws-1".into(),
                relative_path: orig_virtual.clone(),
                offset: 0,
                length: None,
                expected_revision: None,
            })
            .await
            .expect("authorized thread attachment original read must succeed");
        assert_eq!(resp_orig.relative_path, orig_virtual);
        assert!(resp_orig.eof);
        let decoded_orig = STANDARD.decode(&resp_orig.data_base64).unwrap();
        assert_eq!(decoded_orig, png_a);
        assert_eq!(resp_orig.content_sha256.as_deref(), Some(sha256_hex(&png_a).as_str()));
        assert_eq!(resp_orig.mime_hint, "image/png");

        // 2. Authorized read of thread_a's thumbnail succeeds (even if lazily materialized).
        let thumb_disk = attachments_dir.join(att_a.thumbnail_rel_path());
        let _ = std::fs::remove_file(&thumb_disk);
        let thumb_virtual =
            build_thread_attachment_virtual_path(&thread_a, &att_a.thumbnail_rel_path()).unwrap();
        let resp_thumb = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: "sws-1".into(),
                relative_path: thumb_virtual.clone(),
                offset: 0,
                length: None,
                expected_revision: None,
            })
            .await
            .expect("authorized thread attachment thumbnail read must succeed");
        assert_eq!(resp_thumb.relative_path, thumb_virtual);
        assert!(resp_thumb.eof);
        let decoded_thumb = STANDARD.decode(&resp_thumb.data_base64).unwrap();
        assert!(decoded_thumb.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(resp_thumb.mime_hint, "image/png");

        // 3. Cross-thread attachment read MUST be strictly rejected (asking for att_b under thread_a).
        let cross_thread_virtual =
            build_thread_attachment_virtual_path(&thread_a, &att_b.rel_path).unwrap();
        let err_cross = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: "sws-1".into(),
                relative_path: cross_thread_virtual,
                offset: 0,
                length: None,
                expected_revision: None,
            })
            .await
            .expect_err("cross-thread attachment read must be rejected");
        assert_eq!(err_cross.status_code, 404);
        assert_eq!(err_cross.code, "not_found");

        // 4. Unrecorded file inside attachments_dir MUST be strictly rejected.
        let orphan_virtual =
            build_thread_attachment_virtual_path(&thread_a, "orphan-secret.png").unwrap();
        let err_orphan = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: "sws-1".into(),
                relative_path: orphan_virtual,
                offset: 0,
                length: None,
                expected_revision: None,
            })
            .await
            .expect_err("unrecorded attachments_dir file must be rejected");
        assert_eq!(err_orphan.status_code, 404);

        // 5. Path traversal escaping attachments_dir MUST be strictly rejected.
        for traversal in [
            format!(".p4d-thread-attachments/{thread_a}/../host.sqlite"),
            format!(".p4d-thread-attachments/{thread_a}/thumbs/../../host.sqlite"),
            ".p4d-thread-attachments/../host.sqlite".to_string(),
        ] {
            let err = client
                .read_file_bytes(&RemoteReadFileBytesParams {
                    shared_workspace_id: "sws-1".into(),
                    relative_path: traversal.clone(),
                    offset: 0,
                    length: None,
                    expected_revision: None,
                })
                .await
                .expect_err(&format!("traversal must be rejected: {traversal}"));
            assert!(
                matches!(err.status_code, 400 | 403),
                "unexpected status for traversal {traversal}: {err:?}"
            );
        }

        // 6. Regular workspace files remain strictly blocked when allow_read_files == false.
        std::fs::write(ws1_dir.join("note.txt"), b"secret").unwrap();
        let err_ws = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: "sws-1".into(),
                relative_path: "note.txt".into(),
                offset: 0,
                length: None,
                expected_revision: None,
            })
            .await
            .expect_err("workspace file read must still require ReadFiles");
        assert_eq!(err_ws.status_code, 403);
        assert_eq!(err_ws.code, "permission_denied");
    });

    // 7. Revoking ReadThread must immediately block thread attachment reads.
    set_peer_grant(&host, &mobile.host_id, 1, &["sws-1"], PeerCapabilities::default());
    rt.block_on(async {
        let client = PeerRpcClient::connect_tcp(
            &connector,
            &host.host_id,
            &host.listen_addr.to_string(),
        )
        .await
        .expect("connect peer tcp 2");
        let orig_virtual = build_thread_attachment_virtual_path(&thread_a, &att_a.rel_path).unwrap();
        let err_revoked = client
            .read_file_bytes(&RemoteReadFileBytesParams {
                shared_workspace_id: "sws-1".into(),
                relative_path: orig_virtual,
                offset: 0,
                length: None,
                expected_revision: None,
            })
            .await
            .expect_err("revoked ReadThread must block attachment read");
        assert_eq!(err_revoked.status_code, 403);
        assert_eq!(err_revoked.code, "permission_denied");
    });

    host.handle.shutdown();
    mobile.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
