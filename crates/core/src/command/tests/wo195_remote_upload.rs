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
use crate::model::{FilePathAttachment, HarnessKind, ImageAttachment, TranscriptItem, sha256_hex};
use crate::peer::{
    FEATURE_ATTACHMENT_UPLOAD_V1, HostIdentity, LivePeerTrustStore,
    MAX_REMOTE_UPLOAD_CHUNK_BYTES, PeerCapabilities, PeerGrantDraft, PeerMtlsConnector,
    PeerRpcClient, REMOTE_UPLOADS_SUBDIR, RemoteGetCapabilitiesParams, RemoteThreadSendParams,
    RemoteUploadAttachmentBeginParams, RemoteUploadAttachmentChunkParams,
    RemoteUploadAttachmentCommitParams, RemoteUploadPurpose, TrustedPeer,
};
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO195_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo195_temp_dir(tag: &str) -> PathBuf {
    let seq = WO195_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo195-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo195 temp dir");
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

fn mutually_pair(a: &PeerNode, b: &PeerNode, name_a: &str, name_b: &str) {
    a.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: name_a.to_string(),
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
            display_name: name_b.to_string(),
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

fn make_multi_chunk_png() -> Vec<u8> {
    let img = RgbaImage::from_fn(520, 520, |x, y| {
        Rgba([
            ((x * 7 + y * 3) % 256) as u8,
            ((x * 5 ^ y * 11) % 256) as u8,
            ((x + y * 13) % 256) as u8,
            255,
        ])
    });
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut buf), RasterFormat::Png)
        .expect("encode png");
    assert!(buf.len() > MAX_REMOTE_UPLOAD_CHUNK_BYTES);
    buf
}

#[test]
fn wo195_e2e_peer_rpc_chunked_upload_send_message_and_remote_path_jail() {
    let dir = wo195_temp_dir("e2e");
    let host = spawn_peer_node(&dir, "host");
    let mobile = spawn_peer_node(&dir, "mobile");

    mutually_pair(&host, &mobile, "DesktopHost", "AndroidPhone");

    let ws_dir = dir.join("git-repo-clean");
    std::fs::create_dir_all(&ws_dir).unwrap();
    host.handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    let project_id = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    host.handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_id.clone(),
            shared_workspace_id: Some("sws-mobile".into()),
            enabled: true,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.shared_workspace_id == "sws-mobile" =>
        {
            Some(())
        }
        _ => None,
    });

    host.handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project_id.clone(),
            title: "Mobile Upload Thread".into(),
            harness: HarnessKind::Codex,
            native_session_id: None,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
        })
        .unwrap();
    let thread_id = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
        _ => None,
    });

    // Grant read_only first -> upload must be denied with 403 permission_denied.
    set_peer_grant(
        &host,
        &mobile.host_id,
        0,
        &["sws-mobile"],
        PeerCapabilities::read_only(),
    );

    let mobile_identity = HostIdentity::load_or_generate(&mobile.identity_dir).unwrap();
    let host_identity = HostIdentity::load_or_generate(&host.identity_dir).unwrap();
    let trust = Arc::new(LivePeerTrustStore::new());
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: "DesktopHost".into(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = PeerMtlsConnector::new(mobile_identity, trust);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (committed_img, committed_file) = rt.block_on(async {
        let client = PeerRpcClient::connect_tcp(
            &connector,
            &host.host_id,
            &host.listen_addr.to_string(),
        )
        .await
        .expect("connect mTLS peer");

        // 1. Read-only peer cannot upload.
        let ro_err = client
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: "sws-mobile".into(),
                purpose: RemoteUploadPurpose::File,
                file_name: "a.txt".into(),
                mime_type: Some("text/plain".into()),
                total_bytes: 5,
            })
            .await
            .expect_err("read-only peer must be denied upload");
        assert_eq!(ro_err.status_code, 403);
        assert_eq!(ro_err.code, "permission_denied");

        // Upgrade grant to include allow_send (same grant as SendMessage, no extra toggle).
        let mut send_caps = PeerCapabilities::read_only();
        send_caps.allow_send = true;
        set_peer_grant(&host, &mobile.host_id, 1, &["sws-mobile"], send_caps);

        // Capability advertisement includes attachment_upload_v1.
        let caps = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some("sws-mobile".into()),
                refresh: false,
            })
            .await
            .expect("get capabilities");
        assert!(
            caps.features
                .iter()
                .any(|f| f == FEATURE_ATTACHMENT_UPLOAD_V1)
        );

        // Unauthorized workspace fails closed with 404 not_found.
        let ws_err = client
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: "sws-ungranted".into(),
                purpose: RemoteUploadPurpose::File,
                file_name: "a.txt".into(),
                mime_type: None,
                total_bytes: 5,
            })
            .await
            .expect_err("ungranted workspace must return 404");
        assert_eq!(ws_err.status_code, 404);

        // 2. Chunked image upload -> ingest_image_bytes -> ImageAttachment roundtrip.
        let png_bytes = make_multi_chunk_png();
        let png_sha = sha256_hex(&png_bytes);
        let img_begin = client
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: "sws-mobile".into(),
                purpose: RemoteUploadPurpose::Image,
                file_name: "../../camera/photo.png".into(),
                mime_type: Some("image/png".into()),
                total_bytes: png_bytes.len() as u64,
            })
            .await
            .expect("begin image upload");
        assert_eq!(img_begin.safe_file_name, "photo.png");

        let mut off = 0usize;
        while off < png_bytes.len() {
            let end = (off + MAX_REMOTE_UPLOAD_CHUNK_BYTES).min(png_bytes.len());
            let chunk = client
                .upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
                    shared_workspace_id: "sws-mobile".into(),
                    upload_id: img_begin.upload_id.clone(),
                    offset: off as u64,
                    data_base64: STANDARD.encode(&png_bytes[off..end]),
                })
                .await
                .expect("upload image chunk");
            assert_eq!(chunk.received_bytes, end as u64);
            off = end;
        }
        let img_commit = client
            .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
                shared_workspace_id: "sws-mobile".into(),
                upload_id: img_begin.upload_id.clone(),
                expected_sha256: png_sha.clone(),
            })
            .await
            .expect("commit image upload");
        let img_att = img_commit.image_attachment.expect("image_attachment");
        assert_eq!(img_att.sha256, png_sha);

        // 3. Chunked general file upload -> <attachments_dir>/remote-uploads/<id>-<safe_name>.
        let file_bytes = vec![b'P'; 220 * 1024];
        let file_sha = sha256_hex(&file_bytes);
        let file_begin = client
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: "sws-mobile".into(),
                purpose: RemoteUploadPurpose::File,
                file_name: r"..\logs\crash-dump.log".into(),
                mime_type: Some("text/plain".into()),
                total_bytes: file_bytes.len() as u64,
            })
            .await
            .expect("begin file upload");
        assert_eq!(file_begin.safe_file_name, "crash-dump.log");

        let mut f_off = 0usize;
        while f_off < file_bytes.len() {
            let end = (f_off + MAX_REMOTE_UPLOAD_CHUNK_BYTES).min(file_bytes.len());
            client
                .upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
                    shared_workspace_id: "sws-mobile".into(),
                    upload_id: file_begin.upload_id.clone(),
                    offset: f_off as u64,
                    data_base64: STANDARD.encode(&file_bytes[f_off..end]),
                })
                .await
                .expect("upload file chunk");
            f_off = end;
        }
        let file_commit = client
            .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
                shared_workspace_id: "sws-mobile".into(),
                upload_id: file_begin.upload_id.clone(),
                expected_sha256: file_sha,
            })
            .await
            .expect("commit file upload");
        let file_att = file_commit.file_attachment.expect("file_attachment");
        assert!(file_att.path.contains(REMOTE_UPLOADS_SUBDIR));
        assert!(Path::new(&file_att.path).is_file());

        // 4. SendMessage remote path jail: reject forged FilePathAttachment outside remote-uploads/.
        let forged_win = client
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-mobile".into()),
                thread_id: thread_id.clone(),
                message: "read system file".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: vec![FilePathAttachment {
                    path: r"C:\Windows\System32\drivers\etc\hosts".into(),
                    is_dir: false,
                }],
            })
            .await
            .expect_err("forged C:\\Windows\\System32 path must be rejected");
        assert_eq!(forged_win.status_code, 403);
        assert_eq!(forged_win.code, "path_traversal_forbidden");

        let forged_dotdot = client
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-mobile".into()),
                thread_id: thread_id.clone(),
                message: "read passwd".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: vec![FilePathAttachment {
                    path: "../../etc/passwd".into(),
                    is_dir: false,
                }],
            })
            .await
            .expect_err("forged ../../etc/passwd path must be rejected");
        assert_eq!(forged_dotdot.status_code, 403);
        assert_eq!(forged_dotdot.code, "path_traversal_forbidden");

        let forged_img = client
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-mobile".into()),
                thread_id: thread_id.clone(),
                message: "forged img".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: vec![ImageAttachment {
                    id: "img-evil".into(),
                    rel_path: "../host.sqlite".into(),
                    mime_type: "image/png".into(),
                    byte_len: 100,
                    width: 10,
                    height: 10,
                    sha256: "b".repeat(64),
                    file_name: None,
                }],
                file_attachments: Vec::new(),
            })
            .await
            .expect_err("forged image rel_path must be rejected");
        assert_eq!(forged_img.status_code, 403);
        assert_eq!(forged_img.code, "path_traversal_forbidden");

        // 5. Valid SendMessage with empty text + uploaded image & file succeeds end-to-end!
        let send_ok = client
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some("sws-mobile".into()),
                thread_id: thread_id.clone(),
                message: String::new(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: vec![img_att.clone()],
                file_attachments: vec![file_att.clone()],
            })
            .await
            .expect("valid attachment-only send_message must succeed");
        assert_eq!(send_ok["ok"], serde_json::json!(true));

        (img_att, file_att)
    });

    // Verify persisted UserMessage on host SQLite contains both the image and remote-uploads path.
    let db = WorkbenchDb::open(&host.db_path).expect("open host db");
    let page = db.load_transcript_tail(&thread_id, 10).expect("load tail");
    let user_msg = page
        .items
        .iter()
        .find_map(|item| match &item.item {
            TranscriptItem::UserMessage {
                content, images, ..
            } => Some((content.clone(), images.clone())),
            _ => None,
        })
        .expect("persisted user message");
    assert_eq!(user_msg.0, committed_file.path);
    assert_eq!(user_msg.1.len(), 1);
    assert_eq!(user_msg.1[0].sha256, committed_img.sha256);

    // Verify git workspace directory remained completely untouched (zero pollution!).
    assert_eq!(
        std::fs::read_dir(&ws_dir).unwrap().count(),
        0,
        "remote uploads must NEVER create files inside the git workspace"
    );

    mobile.handle.shutdown_sync();
    host.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}
