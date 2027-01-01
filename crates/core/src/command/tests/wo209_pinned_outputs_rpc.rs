use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::super::*;
use crate::model::{HarnessKind, ThreadPinnedOutput, TranscriptItem};
use crate::peer::{
    FEATURE_PINNED_OUTPUTS_V1, HostIdentity, LivePeerTrustStore, PeerCapabilities, PeerGrantDraft,
    PeerMtlsConnector, PeerPushEvent, PeerRpcClient, RemoteGetCapabilitiesParams,
    RemoteListPinnedOutputsParams, RemotePinnedOutputAction, RemotePinnedOutputsResponse,
    RemoteSetPinnedOutputParams, RemoteThreadViewUpdate, SubscribeThreadViewParams, TrustedPeer,
};
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO209_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo209_temp_dir(tag: &str) -> PathBuf {
    let seq = WO209_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo209-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo209 temp dir");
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

struct Wo209PeerNode {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    identity_dir: PathBuf,
    db_path: PathBuf,
}

fn spawn_peer_node(dir: &Path, name: &str) -> Wo209PeerNode {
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
    Wo209PeerNode {
        handle,
        host_id,
        listen_addr,
        identity_dir,
        db_path,
    }
}

fn mutually_pair(a: &Wo209PeerNode, b: &Wo209PeerNode) {
    a.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "host-a".into(),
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
            display_name: "host-b".into(),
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
    host: &Wo209PeerNode,
    peer_id: &str,
    expected_version: i64,
    allow_all_workspaces: bool,
    ws_ids: &[&str],
    capabilities: PeerCapabilities,
) {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".to_string()]);
    host.handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version,
            draft: PeerGrantDraft {
                allow_all_workspaces,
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

fn open_workspace(host: &Wo209PeerNode, ws_dir: &Path) -> String {
    std::fs::create_dir_all(ws_dir).unwrap();
    host.handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().into_owned(),
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    })
}

fn open_shared_workspace(host: &Wo209PeerNode, ws_dir: &Path, sws_id: &str) -> (String, String) {
    let project_id = open_workspace(host, ws_dir);
    host.handle
        .try_send(UiCommand::SetSharedWorkspaceEnabled {
            project_id: project_id.clone(),
            shared_workspace_id: Some(sws_id.to_string()),
            enabled: true,
        })
        .unwrap();
    let sws = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.project_id == project_id && workspace.enabled =>
        {
            Some(workspace.shared_workspace_id)
        }
        _ => None,
    });
    (project_id, sws)
}

fn create_thread(host: &Wo209PeerNode, project_id: &str, title: &str) -> String {
    host.handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project_id.to_string(),
            title: title.to_string(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.4".to_string()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } if thread.workspace_id == project_id => {
            Some(thread.id)
        }
        _ => None,
    })
}

fn seed_transcript_items(host: &Wo209PeerNode, thread_id: &str) -> Vec<(String, i64)> {
    let mut db = WorkbenchDb::open(&host.db_path).expect("open host sqlite");
    let user_item = TranscriptItem::user("u-msg-1", "请帮我总结 WO-209 的架构设计", "15:00");
    let asst_item_1 = TranscriptItem::assistant(
        "a-msg-2",
        "## 架构总结\n第一段核心结论：采用 Peer RPC 与 opted-in 实时流推送。",
        "15:01",
        false,
    );
    let asst_item_2 = TranscriptItem::assistant(
        "a-msg-3",
        "验收清单已全部确认，桌面端与移动端共享同一张 thread_pinned_outputs 表。",
        "15:02",
        false,
    );
    let now = unix_epoch_ms();
    let s1 = db
        .append_transcript_item(thread_id, &user_item, now)
        .expect("append user item");
    let s2 = db
        .append_transcript_item(thread_id, &asst_item_1, now + 1)
        .expect("append assistant item 1");
    let s3 = db
        .append_transcript_item(thread_id, &asst_item_2, now + 2)
        .expect("append assistant item 2");
    vec![
        ("u-msg-1".to_string(), s1),
        ("a-msg-2".to_string(), s2),
        ("a-msg-3".to_string(), s3),
    ]
}

async fn connect_rpc_client(
    client_node: &Wo209PeerNode,
    server_node: &Wo209PeerNode,
) -> PeerRpcClient {
    let client_id = HostIdentity::load_or_generate(&client_node.identity_dir).unwrap();
    let server_id = HostIdentity::load_or_generate(&server_node.identity_dir).unwrap();
    let trust = LivePeerTrustStore::new();
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: server_node.host_id.clone(),
            display_name: "server".into(),
            cert_sha256: server_id.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = PeerMtlsConnector::new(client_id, Arc::new(trust));
    PeerRpcClient::connect_tcp(
        &connector,
        &server_node.host_id,
        &server_node.listen_addr.to_string(),
    )
    .await
    .expect("connect direct peer rpc client")
}

#[test]
fn wo209_capabilities_advertise_pinned_outputs_v1_and_serde_roundtrip() {
    assert_eq!(FEATURE_PINNED_OUTPUTS_V1, "pinned_outputs_v1");
    assert_eq!(
        crate::command::FEATURE_PINNED_OUTPUTS_V1,
        "pinned_outputs_v1"
    );

    // Strict deny_unknown_fields on request params & tagged actions
    assert!(
        serde_json::from_str::<RemoteListPinnedOutputsParams>(
            r#"{"thread_id":"thr-1","bogus":true}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<RemoteSetPinnedOutputParams>(
            r#"{"thread_id":"thr-1","action":{"kind":"clear"},"extra":1}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<RemotePinnedOutputAction>(
            r#"{"kind":"unpin","item_id":"msg-1","extra":1}"#
        )
        .is_err()
    );

    // Tagged action serde roundtrip
    let pin = RemotePinnedOutputAction::Pin {
        item_id: "msg-2".into(),
        item_seq: 42,
        preview_text: "## 核心结论".into(),
    };
    let pin_val = serde_json::to_value(&pin).expect("serialize pin action");
    assert_eq!(pin_val["kind"], "pin");
    assert_eq!(
        serde_json::from_value::<RemotePinnedOutputAction>(pin_val).unwrap(),
        pin
    );

    let unpin = RemotePinnedOutputAction::Unpin {
        item_id: "msg-2".into(),
    };
    let unpin_val = serde_json::to_value(&unpin).expect("serialize unpin action");
    assert_eq!(unpin_val["kind"], "unpin");
    assert_eq!(
        serde_json::from_value::<RemotePinnedOutputAction>(unpin_val).unwrap(),
        unpin
    );

    let clear = RemotePinnedOutputAction::Clear;
    let clear_val = serde_json::to_value(&clear).expect("serialize clear action");
    assert_eq!(clear_val["kind"], "clear");
    assert_eq!(
        serde_json::from_value::<RemotePinnedOutputAction>(clear_val).unwrap(),
        clear
    );

    // RemotePinnedOutputsResponse wire roundtrip
    let resp = RemotePinnedOutputsResponse {
        host_id: "wb-host-1".into(),
        thread_id: "thr-1".into(),
        pinned_outputs: vec![ThreadPinnedOutput {
            thread_id: "thr-1".into(),
            item_id: "msg-2".into(),
            item_seq: 42,
            preview_text: "核心结论".into(),
            pinned_at_ms: 1_750_000_000_000,
        }],
    };
    let resp_val = serde_json::to_value(&resp).expect("serialize response");
    assert_eq!(
        serde_json::from_value::<RemotePinnedOutputsResponse>(resp_val).unwrap(),
        resp
    );

    // RemoteThreadViewUpdate::PinnedOutputsUpdated wire tag roundtrip
    let update = RemoteThreadViewUpdate::PinnedOutputsUpdated {
        thread_id: "thr-1".into(),
        pinned_outputs: vec![ThreadPinnedOutput {
            thread_id: "thr-1".into(),
            item_id: "msg-2".into(),
            item_seq: 42,
            preview_text: "核心结论".into(),
            pinned_at_ms: 1_750_000_000_000,
        }],
    };
    let update_val = serde_json::to_value(&update).expect("serialize update");
    assert_eq!(update_val["update_type"], "pinned_outputs_updated");
    assert_eq!(
        serde_json::from_value::<RemoteThreadViewUpdate>(update_val).unwrap(),
        update
    );

    // Live capabilities advertisement gated by PeerCapabilityKind::ReadThread
    let dir = wo209_temp_dir("caps");
    let host = spawn_peer_node(&dir, "host");
    let mobile = spawn_peer_node(&dir, "mobile");
    mutually_pair(&host, &mobile);
    let (_proj_id, sws_id) = open_shared_workspace(&host, &dir.join("ws"), "sws-caps");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. Grant WITH ReadThread -> advertises pinned_outputs_v1
    let mut caps_with_read = PeerCapabilities::default();
    caps_with_read.allow_read_thread = true;
    set_peer_grant(&host, &mobile.host_id, 0, false, &[&sws_id], caps_with_read);

    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &host).await;
        let resp = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: false,
            })
            .await
            .expect("get_capabilities with ReadThread");
        assert!(
            resp.features.iter().any(|f| f == FEATURE_PINNED_OUTPUTS_V1),
            "expected pinned_outputs_v1 in features, got {:?}",
            resp.features
        );
    });

    // 2. Grant WITHOUT ReadThread -> does NOT advertise pinned_outputs_v1
    let mut caps_no_read = PeerCapabilities::default();
    caps_no_read.allow_list_threads = true;
    caps_no_read.allow_read_thread = false;
    set_peer_grant(&host, &mobile.host_id, 1, false, &[&sws_id], caps_no_read);

    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &host).await;
        let resp = client
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: false,
            })
            .await
            .expect("get_capabilities without ReadThread");
        assert!(
            !resp.features.iter().any(|f| f == FEATURE_PINNED_OUTPUTS_V1),
            "pinned_outputs_v1 must not be advertised without ReadThread, got {:?}",
            resp.features
        );
    });

    host.handle.shutdown();
    mobile.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo209_list_and_set_pinned_outputs_persists_sqlite_and_emits_desktop_event() {
    let dir = wo209_temp_dir("crud");
    let host = spawn_peer_node(&dir, "host");
    let mobile = spawn_peer_node(&dir, "mobile");
    mutually_pair(&host, &mobile);

    let (proj_id, sws_id) = open_shared_workspace(&host, &dir.join("ws"), "sws-crud");
    let thread_id = create_thread(&host, &proj_id, "WO-209 Pin CRUD");
    let seeded = seed_transcript_items(&host, &thread_id);
    let (user_id, user_seq) = seeded[0].clone();
    let (asst1_id, asst1_seq) = seeded[1].clone();
    let (asst2_id, asst2_seq) = seeded[2].clone();

    let mut caps = PeerCapabilities::default();
    caps.allow_read_thread = true;
    caps.allow_send = true;
    set_peer_grant(&host, &mobile.host_id, 0, false, &[&sws_id], caps);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &host).await;

        // Initial list is empty
        let initial = client
            .list_pinned_outputs(&RemoteListPinnedOutputsParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
            })
            .await
            .expect("initial list_pinned_outputs");
        assert_eq!(initial.host_id, host.host_id);
        assert_eq!(initial.thread_id, thread_id);
        assert!(initial.pinned_outputs.is_empty());

        // Malformed Pin validations: empty item_id -> 400, non-positive seq -> 400, unknown item_id -> 404
        let bad_empty = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Pin {
                    item_id: "   ".into(),
                    item_seq: asst1_seq,
                    preview_text: "test".into(),
                },
            })
            .await
            .expect_err("empty item_id must return 400");
        assert_eq!(bad_empty.status_code, 400);

        let bad_seq = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Pin {
                    item_id: asst1_id.clone(),
                    item_seq: 0,
                    preview_text: "test".into(),
                },
            })
            .await
            .expect_err("non-positive item_seq must return 400");
        assert_eq!(bad_seq.status_code, 400);

        let missing_item = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Pin {
                    item_id: "nonexistent-msg-999".into(),
                    item_seq: 999,
                    preview_text: "test".into(),
                },
            })
            .await
            .expect_err("missing transcript item must return 404");
        assert_eq!(missing_item.status_code, 404);

        // Pin assistant message #2 (higher seq) first, then user message #1 (lower seq) -> stored sorted ASC
        let pin_resp_1 = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Pin {
                    item_id: asst2_id.clone(),
                    item_seq: asst2_seq,
                    preview_text: "### 验收清单\n详细内容".into(),
                },
            })
            .await
            .expect("pin asst2");
        assert_eq!(pin_resp_1.pinned_outputs.len(), 1);
        assert_eq!(pin_resp_1.pinned_outputs[0].item_id, asst2_id);
        assert_eq!(pin_resp_1.pinned_outputs[0].item_seq, asst2_seq);
        assert_eq!(pin_resp_1.pinned_outputs[0].preview_text, "验收清单");

        // Desktop receives CoreEvent::ThreadPinnedOutputsUpdated immediately
        let desktop_ev_1 = recv_matching(&host.handle, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ThreadPinnedOutputsUpdated {
                thread_id: tid,
                pinned_outputs,
            } if tid == thread_id && pinned_outputs.len() == 1 => Some(pinned_outputs),
            _ => None,
        });
        assert_eq!(desktop_ev_1[0].item_id, asst2_id);

        // Pin user message as well
        let pin_resp_2 = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Pin {
                    item_id: user_id.clone(),
                    item_seq: user_seq,
                    preview_text: "请帮我总结 WO-209 的架构设计".into(),
                },
            })
            .await
            .expect("pin user msg");
        assert_eq!(pin_resp_2.pinned_outputs.len(), 2);
        assert_eq!(pin_resp_2.pinned_outputs[0].item_id, user_id);
        assert_eq!(pin_resp_2.pinned_outputs[1].item_id, asst2_id);

        let desktop_ev_2 = recv_matching(&host.handle, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ThreadPinnedOutputsUpdated {
                thread_id: tid,
                pinned_outputs,
            } if tid == thread_id && pinned_outputs.len() == 2 => Some(pinned_outputs),
            _ => None,
        });
        assert_eq!(desktop_ev_2.len(), 2);

        // Verify SQLite persistence directly
        {
            let db = WorkbenchDb::open(&host.db_path).expect("reopen sqlite");
            let stored = db.list_thread_pinned_outputs(&thread_id).unwrap();
            assert_eq!(stored.len(), 2);
            assert_eq!(stored[0].item_id, user_id);
            assert_eq!(stored[1].item_id, asst2_id);
        }

        // Unpin user message
        let unpin_resp = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Unpin {
                    item_id: user_id.clone(),
                },
            })
            .await
            .expect("unpin user msg");
        assert_eq!(unpin_resp.pinned_outputs.len(), 1);
        assert_eq!(unpin_resp.pinned_outputs[0].item_id, asst2_id);

        let desktop_ev_3 = recv_matching(&host.handle, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ThreadPinnedOutputsUpdated {
                thread_id: tid,
                pinned_outputs,
            } if tid == thread_id && pinned_outputs.len() == 1 => Some(pinned_outputs),
            _ => None,
        });
        assert_eq!(desktop_ev_3[0].item_id, asst2_id);

        // Clear all pinned outputs
        let clear_resp = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                action: RemotePinnedOutputAction::Clear,
            })
            .await
            .expect("clear pinned outputs");
        assert!(clear_resp.pinned_outputs.is_empty());

        let desktop_ev_4 = recv_matching(&host.handle, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ThreadPinnedOutputsUpdated {
                thread_id: tid,
                pinned_outputs,
            } if tid == thread_id && pinned_outputs.is_empty() => Some(pinned_outputs),
            _ => None,
        });
        assert!(desktop_ev_4.is_empty());

        let listed_after_clear = client
            .list_pinned_outputs(&RemoteListPinnedOutputsParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
            })
            .await
            .expect("list after clear");
        assert!(listed_after_clear.pinned_outputs.is_empty());

        let _ = (asst1_id, asst1_seq);
    });

    host.handle.shutdown();
    mobile.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo209_auth_enforces_send_for_mutations_and_rejects_unauthorized_thread() {
    let dir = wo209_temp_dir("auth");
    let host = spawn_peer_node(&dir, "host");
    let mobile = spawn_peer_node(&dir, "mobile");
    mutually_pair(&host, &mobile);

    let (proj_allowed, sws_allowed) =
        open_shared_workspace(&host, &dir.join("ws-allowed"), "sws-allowed");
    let (proj_unshared, _sws_other) =
        open_shared_workspace(&host, &dir.join("ws-denied"), "sws-denied");

    let allowed_tid = create_thread(&host, &proj_allowed, "Allowed Thread");
    let denied_tid = create_thread(&host, &proj_unshared, "Denied Thread");
    let seeded = seed_transcript_items(&host, &allowed_tid);
    let (asst_id, asst_seq) = seeded[1].clone();

    // Read-only grant: ReadThread = true, Send = false, only sws_allowed
    let mut ro_caps = PeerCapabilities::default();
    ro_caps.allow_read_thread = true;
    ro_caps.allow_send = false;
    set_peer_grant(&host, &mobile.host_id, 0, false, &[&sws_allowed], ro_caps);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &host).await;

        // Read-only client CAN list_pinned_outputs on authorized thread
        let listed = client
            .list_pinned_outputs(&RemoteListPinnedOutputsParams {
                shared_workspace_id: Some(sws_allowed.clone()),
                thread_id: allowed_tid.clone(),
            })
            .await
            .expect("read-only client can list_pinned_outputs");
        assert!(listed.pinned_outputs.is_empty());

        // Read-only client CANNOT mutate via set_pinned_output -> 403 permission_denied
        for action in [
            RemotePinnedOutputAction::Pin {
                item_id: asst_id.clone(),
                item_seq: asst_seq,
                preview_text: "blocked".into(),
            },
            RemotePinnedOutputAction::Unpin {
                item_id: asst_id.clone(),
            },
            RemotePinnedOutputAction::Clear,
        ] {
            let err = client
                .set_pinned_output(&RemoteSetPinnedOutputParams {
                    shared_workspace_id: Some(sws_allowed.clone()),
                    thread_id: allowed_tid.clone(),
                    action,
                })
                .await
                .expect_err("read-only viewer must be rejected with 403");
            assert_eq!(err.status_code, 403);
            assert_eq!(err.code, "permission_denied");
        }

        // Unauthorized thread rejected with 404 on list_pinned_outputs
        let denied_list = client
            .list_pinned_outputs(&RemoteListPinnedOutputsParams {
                shared_workspace_id: None,
                thread_id: denied_tid.clone(),
            })
            .await
            .expect_err("unauthorized thread must return 404");
        assert_eq!(denied_list.status_code, 404);
    });

    // Upgrade grant to include Send, still restricted to sws_allowed -> unauthorized thread rejected 404 on set_pinned_output
    let mut rw_caps = PeerCapabilities::default();
    rw_caps.allow_read_thread = true;
    rw_caps.allow_send = true;
    set_peer_grant(&host, &mobile.host_id, 1, false, &[&sws_allowed], rw_caps);

    rt.block_on(async {
        let client = connect_rpc_client(&mobile, &host).await;
        let denied_set = client
            .set_pinned_output(&RemoteSetPinnedOutputParams {
                shared_workspace_id: None,
                thread_id: denied_tid.clone(),
                action: RemotePinnedOutputAction::Clear,
            })
            .await
            .expect_err("unauthorized thread set_pinned_output must return 404");
        assert_eq!(denied_set.status_code, 404);
    });

    host.handle.shutdown();
    mobile.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo209_opted_in_live_stream_isolates_legacy_clients_from_pinned_outputs_updates() {
    let dir = wo209_temp_dir("stream");
    let host = spawn_peer_node(&dir, "host");
    let mobile = spawn_peer_node(&dir, "mobile");
    mutually_pair(&host, &mobile);

    let (proj_id, sws_id) = open_shared_workspace(&host, &dir.join("ws"), "sws-stream");
    let thread_id = create_thread(&host, &proj_id, "Stream Isolation");
    let seeded = seed_transcript_items(&host, &thread_id);
    let (asst_id, asst_seq) = seeded[1].clone();

    let mut caps = PeerCapabilities::default();
    caps.allow_read_thread = true;
    caps.allow_send = true;
    set_peer_grant(&host, &mobile.host_id, 0, false, &[&sws_id], caps);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        // Two separate mTLS connections: legacy (never calls list/set_pinned_output) & modern (opts in)
        let legacy_client = connect_rpc_client(&mobile, &host).await;
        let modern_client = connect_rpc_client(&mobile, &host).await;

        let legacy_sub = legacy_client
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                after_seq: None,
                tail_limit: Some(20),
                queue_capacity: Some(64),
            })
            .await
            .expect("legacy subscribe");
        let modern_sub = modern_client
            .subscribe_thread_view(&SubscribeThreadViewParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
                after_seq: None,
                tail_limit: Some(20),
                queue_capacity: Some(64),
            })
            .await
            .expect("modern subscribe");

        // Modern client opts in by calling list_pinned_outputs
        let init_pins = modern_client
            .list_pinned_outputs(&RemoteListPinnedOutputsParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: thread_id.clone(),
            })
            .await
            .expect("modern opt-in list_pinned_outputs");
        assert!(init_pins.pinned_outputs.is_empty());

        // Desktop pins a message -> modern client MUST receive PinnedOutputsUpdated, legacy MUST NOT
        host.handle
            .try_send(UiCommand::PinThreadOutput {
                thread_id: thread_id.clone(),
                item_id: asst_id.clone(),
                item_seq: asst_seq,
                preview_text: "## 桌面端置顶同步测试".into(),
            })
            .unwrap();

        // Receive PinnedOutputsUpdated on modern client
        let modern_push = tokio::time::timeout(Duration::from_secs(3), modern_client.recv_push_event())
            .await
            .expect("modern client timed out waiting for PinnedOutputsUpdated")
            .expect("modern client push event");
        match modern_push {
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                thread_id: ev_tid,
                update:
                    RemoteThreadViewUpdate::PinnedOutputsUpdated {
                        thread_id: upd_tid,
                        pinned_outputs,
                    },
                ..
            } => {
                assert_eq!(subscription_id, modern_sub.subscription_id);
                assert_eq!(ev_tid, thread_id);
                assert_eq!(upd_tid, thread_id);
                assert_eq!(pinned_outputs.len(), 1);
                assert_eq!(pinned_outputs[0].item_id, asst_id);
                assert_eq!(pinned_outputs[0].preview_text, "桌面端置顶同步测试");
            }
            other => panic!("expected PinnedOutputsUpdated on modern client, got {other:?}"),
        }

        // Send a ThreadTitleUpdated barrier so we can verify deterministically that legacy_client
        // receives ThreadTitleUpdated with ZERO PinnedOutputsUpdated preceding it!
        host.handle
            .try_send(UiCommand::RenameThread {
                thread_id: thread_id.clone(),
                title: "Barrier Title".into(),
            })
            .unwrap();

        let legacy_push = tokio::time::timeout(Duration::from_secs(3), legacy_client.recv_push_event())
            .await
            .expect("legacy client timed out waiting for ThreadTitleUpdated barrier")
            .expect("legacy client push event");
        match legacy_push {
            PeerPushEvent::ThreadViewUpdate {
                subscription_id,
                update: RemoteThreadViewUpdate::ThreadTitleUpdated { title },
                ..
            } => {
                assert_eq!(subscription_id, legacy_sub.subscription_id);
                assert_eq!(title, "Barrier Title");
            }
            other => panic!(
                "legacy non-opted-in client must NEVER receive PinnedOutputsUpdated; got {other:?}"
            ),
        }

        // Drain the barrier title event on modern_client, then test Desktop Clear -> modern receives empty pinned_outputs
        let modern_barrier =
            tokio::time::timeout(Duration::from_secs(3), modern_client.recv_push_event())
                .await
                .expect("modern barrier")
                .expect("modern barrier event");
        assert!(matches!(
            modern_barrier,
            PeerPushEvent::ThreadViewUpdate {
                update: RemoteThreadViewUpdate::ThreadTitleUpdated { .. },
                ..
            }
        ));

        host.handle
            .try_send(UiCommand::ClearThreadPinnedOutputs {
                thread_id: thread_id.clone(),
            })
            .unwrap();
        let modern_clear =
            tokio::time::timeout(Duration::from_secs(3), modern_client.recv_push_event())
                .await
                .expect("modern clear push")
                .expect("modern clear event");
        match modern_clear {
            PeerPushEvent::ThreadViewUpdate {
                update:
                    RemoteThreadViewUpdate::PinnedOutputsUpdated {
                        thread_id: upd_tid,
                        pinned_outputs,
                    },
                ..
            } => {
                assert_eq!(upd_tid, thread_id);
                assert!(pinned_outputs.is_empty());
            }
            other => panic!("expected empty PinnedOutputsUpdated after clear, got {other:?}"),
        }
    });

    host.handle.shutdown();
    mobile.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
