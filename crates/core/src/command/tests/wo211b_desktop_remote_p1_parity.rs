use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::super::*;
use crate::context::{FactKind, FactScopeKind};
use crate::control::SessionControlCommand;
use crate::control::pipe::{PipeControlRequest, handle_pipe_request_line};
use crate::model::{
    HarnessKind, RemoteNewThreadDraft, SequencedTranscriptItem, SlashSkillEntry,
    SlashSkillSource, ThinkingLevel, ThreadPinnedOutput, ThreadRunState, TranscriptItem,
    TranscriptPage, WorkbenchStore,
};
use crate::peer::{
    FEATURE_CONTEXT_PROPOSALS_V1, FEATURE_REMOTE_STEER_V1, HostIdentity, LivePeerTrustStore,
    METHOD_GET_CAPABILITIES, METHOD_LIST_CONTEXT_PROPOSALS, METHOD_LIST_PINNED_OUTPUTS,
    METHOD_SUBSCRIBE_THREAD_VIEW, METHOD_THREAD_SEND, PairedPeerRecord, PeerCapabilities,
    PeerGrantDraft, PeerMtlsAcceptor, PeerRpcFrame, RemoteCapabilitiesResponse,
    RemoteContextProposalDecision, RemotePinnedOutputAction, RemoteThreadSendParams,
    RemoteThreadSummary, RemoteThreadViewUpdate, SubscribeThreadViewResponse, TrustedPeer,
    read_rpc_frame, write_rpc_frame,
};
use crate::store::schema::CURRENT_SCHEMA_VERSION;
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO211B_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo211b_temp_dir(tag: &str) -> PathBuf {
    let seq = WO211B_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo211b-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo211b temp dir");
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

struct Wo211bPeerNode {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    db_path: PathBuf,
}

fn spawn_peer_node(
    dir: &Path,
    name: &str,
    codex_factory: Option<CodexClientFactory>,
) -> Wo211bPeerNode {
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
        .with_peer_identity_dir(Some(identity_dir))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = match codex_factory {
        Some(factory) => CoreRuntime::spawn_file_with_codex_factory(db_path.clone(), cfg, factory),
        None => CoreRuntime::spawn_file(db_path.clone(), cfg),
    };
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    Wo211bPeerNode {
        handle,
        host_id,
        listen_addr,
        db_path,
    }
}

fn mutually_pair(a: &Wo211bPeerNode, b: &Wo211bPeerNode) {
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
    host: &Wo211bPeerNode,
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

fn open_shared_workspace(host: &Wo211bPeerNode, ws_dir: &Path, sws_id: &str) -> (String, String) {
    std::fs::create_dir_all(ws_dir).unwrap();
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

fn create_host_thread(host: &Wo211bPeerNode, project_id: &str, title: &str) -> String {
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

fn submit_context_proposal(
    host: &Wo211bPeerNode,
    thread_id: &str,
    req_id: &str,
    args: serde_json::Value,
) -> (String, i64) {
    let cred = host
        .handle
        .session_credentials()
        .issue(thread_id, HarnessKind::Codex, None)
        .expect("issue session cred");
    let req_line = serde_json::to_string(&PipeControlRequest {
        token: cred.token,
        command: SessionControlCommand::ContextPropose,
        request_id: Some(req_id.to_string()),
        args,
        client_schema_version: Some(CURRENT_SCHEMA_VERSION),
    })
    .unwrap();
    let resp = handle_pipe_request_line(
        &req_line,
        host.handle.session_credentials(),
        host.handle.control(),
    );
    assert!(resp.ok, "context propose {req_id} must succeed: {resp:?}");
    let data = resp.data.expect("proposal data");
    (
        data["proposal_id"].as_str().unwrap().to_string(),
        data["proposal_seq"].as_i64().unwrap(),
    )
}

/// Lightweight real-mTLS mock peer server backed by a custom RPC handler so we can test exact wire
/// payloads and legacy host behaviors (`deny_unknown_fields`, omitted features, unknown RPC methods)
/// directly against `CoreWorker` + `PeerRpcClient`.
struct MockLegacyServer {
    host_id: String,
    stop: Arc<AtomicBool>,
}

impl Drop for MockLegacyServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn spawn_client_and_mock_server<F>(
    dir: &Path,
    tag: &str,
    handler: F,
) -> (Wo211bPeerNode, MockLegacyServer)
where
    F: Fn(&str, &serde_json::Value) -> Result<serde_json::Value, (u16, String, String)>
        + Send
        + Sync
        + 'static,
{
    let client_dir = dir.join(format!("client-{tag}"));
    std::fs::create_dir_all(&client_dir).unwrap();
    let client_id_dir = client_dir.join("peer_identity");
    let client_identity = HostIdentity::load_or_generate(&client_id_dir).unwrap();
    let client_db_path = client_dir.join("client.sqlite");

    let server_id_dir = dir.join(format!("mock-{tag}-id"));
    let server_identity = HostIdentity::load_or_generate(&server_id_dir).unwrap();
    let server_host_id = server_identity.host_id().to_string();
    let server_cert_sha = server_identity.cert_sha256().to_string();

    let server_trust = Arc::new(LivePeerTrustStore::new());
    server_trust
        .upsert_active_peer(TrustedPeer {
            host_id: client_identity.host_id().to_string(),
            display_name: "desktop-client".into(),
            cert_sha256: client_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let acceptor = Arc::new(PeerMtlsAcceptor::new(&server_identity, server_trust).unwrap());

    let std_listener = std::net::TcpListener::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        0,
    ))
    .unwrap();
    let listen_addr = std_listener.local_addr().unwrap();
    std_listener.set_nonblocking(true).unwrap();

    // Seed paired peer row into client SQLite BEFORE spawning client CoreRuntime so the
    // peer trust store & dial target automatically trust the mock server.
    {
        let mut db = WorkbenchDb::open(&client_db_path).expect("open client sqlite");
        let now = unix_epoch_ms();
        db.upsert_paired_peer(&PairedPeerRecord {
            host_id: server_host_id.clone(),
            display_name: format!("legacy-{tag}"),
            cert_sha256: server_cert_sha,
            endpoints: vec![listen_addr.to_string()],
            relay_url: None,
            paired_at_ms: now,
            revoked: false,
            updated_at_ms: now,
        })
        .expect("seed paired peer for mock server");
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handler = Arc::new(handler);
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            while !stop_bg.load(Ordering::Acquire) {
                let accept =
                    tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
                let Ok(Ok((tcp, _))) = accept else {
                    continue;
                };
                let acceptor = Arc::clone(&acceptor);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Ok(authed) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (mut reader, mut writer) = tokio::io::split(authed);
                    while let Ok(Some(frame)) = read_rpc_frame(&mut reader).await {
                        if let PeerRpcFrame::Request { id, method, params } = frame {
                            let resp = match handler(&method, &params) {
                                Ok(result) => PeerRpcFrame::Response {
                                    id,
                                    ok: true,
                                    status_code: 200,
                                    error_code: None,
                                    error_message: None,
                                    result: Some(result),
                                },
                                Err((status_code, code, msg)) => PeerRpcFrame::Response {
                                    id,
                                    ok: false,
                                    status_code,
                                    error_code: Some(code),
                                    error_message: Some(msg),
                                    result: None,
                                },
                            };
                            if write_rpc_frame(&mut writer, &resp).await.is_err() {
                                break;
                            }
                        }
                    }
                });
            }
        });
    });

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(client_id_dir))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let handle = CoreRuntime::spawn_file(client_db_path.clone(), cfg);
    let (host_id, client_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    let client_node = Wo211bPeerNode {
        handle,
        host_id,
        listen_addr: client_addr,
        db_path: client_db_path,
    };
    let mock = MockLegacyServer {
        host_id: server_host_id,
        stop,
    };
    (client_node, mock)
}

#[test]
fn wo211b_p1_1_remote_context_proposals_open_live_stream_resolve_and_legacy_compat() {
    let dir = wo211b_temp_dir("p1-1-proposals");
    let host = spawn_peer_node(&dir, "host", None);
    let client = spawn_peer_node(&dir, "client", None);
    mutually_pair(&host, &client);

    let (project_id, sws_id) = open_shared_workspace(&host, &dir.join("ws"), "sws-p1-1");
    set_peer_grant(
        &host,
        &client.host_id,
        0,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );
    let thread_id = create_host_thread(&host, &project_id, "Remote Proposals Thread");
    host.handle
        .try_send(UiCommand::SetThreadLongSessionEnabled {
            thread_id: thread_id.clone(),
            enabled: true,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadContextInspectorLoaded(snap)
            if snap.thread_id == thread_id && snap.approval_rule_enabled =>
        {
            Some(())
        }
        _ => None,
    });

    // 1. Seed initial pending proposal on host BEFORE Desktop opens remote thread.
    let (p1_id, _p1_seq) = submit_context_proposal(
        &host,
        &thread_id,
        "req-p1-1",
        json!({
            "kind": "fact",
            "topic_key": "deploy.target",
            "fact_kind": "task_constraint",
            "content": "WO-211B 必须在独立 worktree 上串行构建。",
            "suggested_scope": "thread",
            "rationale": "用户固定约束"
        }),
    );

    // 2. Desktop opens remote thread -> receives initial RemoteContextProposalsLoaded via stream sync.
    client
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            tail_limit: 50,
            stream_queue_capacity: None,
        })
        .unwrap();

    let mut opened = false;
    let mut initial_proposals = None;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && (!opened || initial_proposals.is_none()) {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemoteThreadOpened {
                    host_id, thread, ..
                } if host_id == host.host_id && thread.thread_id == thread_id => {
                    opened = true;
                }
                CoreEvent::RemoteContextProposalsLoaded {
                    host_id,
                    thread_id: tid,
                    supported,
                    pending_proposals,
                } if host_id == host.host_id && tid == thread_id => {
                    assert!(supported, "modern host must report supported=true");
                    initial_proposals = Some(pending_proposals);
                }
                _ => {}
            }
        }
    }
    assert!(opened, "must receive RemoteThreadOpened");
    let props = initial_proposals.expect("must receive initial RemoteContextProposalsLoaded");
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].proposal_id, p1_id);

    // 3. Host AI proposes a second fact while Desktop is live-subscribed -> live ContextProposalsUpdated push!
    let (p2_id, _p2_seq) = submit_context_proposal(
        &host,
        &thread_id,
        "req-p1-2",
        json!({
            "kind": "fact",
            "topic_key": "release.branch",
            "fact_kind": "acceptance_criteria",
            "content": "发布分支不得直接合并进 main。",
            "suggested_scope": "project",
            "rationale": "流程要求"
        }),
    );

    let pushed = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadUpdated {
            host_id,
            thread_id: tid,
            update:
                RemoteThreadViewUpdate::ContextProposalsUpdated {
                    pending_proposals, ..
                },
            ..
        } if host_id == host.host_id && tid == thread_id && pending_proposals.len() == 2 => {
            Some(pending_proposals)
        }
        _ => None,
    });
    assert!(pushed.iter().any(|p| p.proposal_id == p2_id));

    // 4. Desktop resolves p1 via ResolveRemoteContextProposal -> resolved event + host DB fact persisted!
    client
        .handle
        .try_send(UiCommand::ResolveRemoteContextProposal {
            operation_id: "op-wo211b-resolve-1".into(),
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            proposal_id: p1_id.clone(),
            decision: RemoteContextProposalDecision::ApproveFact {
                scope: FactScopeKind::Thread,
                topic_key: "deploy.target".into(),
                fact_kind: FactKind::TaskConstraint,
                content: "WO-211B 必须在独立 worktree 上串行构建。".into(),
            },
        })
        .unwrap();

    let resolved_remaining =
        recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteContextProposalResolved {
                operation_id,
                host_id,
                thread_id: tid,
                proposal_id,
                ok,
                pending_proposals,
                error_message,
                ..
            } if host_id == host.host_id
                && tid == thread_id
                && proposal_id == p1_id
                && operation_id == "op-wo211b-resolve-1" =>
            {
                assert!(ok, "resolve must succeed: {error_message:?}");
                Some(pending_proposals)
            }
            _ => None,
        });
    assert_eq!(resolved_remaining.len(), 1);
    assert_eq!(resolved_remaining[0].proposal_id, p2_id);

    // 5. Legacy host compat: mock host WITHOUT `context_proposals_v1` (rejecting unknown methods).
    let list_proposals_called = Arc::new(AtomicUsize::new(0));
    let list_proposals_called_srv = Arc::clone(&list_proposals_called);
    let legacy_host_id_slot: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let legacy_host_id_srv = Arc::clone(&legacy_host_id_slot);

    let (legacy_client, legacy_mock) =
        spawn_client_and_mock_server(&dir, "legacy-p1-1", move |method, _params| {
            let hid = legacy_host_id_srv.lock().unwrap().clone();
            match method {
                METHOD_SUBSCRIBE_THREAD_VIEW => Ok(serde_json::to_value(
                    SubscribeThreadViewResponse {
                        subscription_id: 1,
                        host_id: hid.clone(),
                        thread: RemoteThreadSummary {
                            host_id: hid,
                            shared_workspace_id: "sws-legacy".into(),
                            thread_id: "thr-legacy".into(),
                            title: "Legacy Thread".into(),
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.4".into()),
                            thinking_level: None,
                            permission_mode: None,
                            state: ThreadRunState::Idle,
                            updated_label: "刚刚".into(),
                            updated_at_ms: 1000,
                            total_transcript_items: 0,
                            parent_thread_id: None,
                            delegation_request_id: None,
                            delegation_phase: None,
                            pending_interaction_count: 0,
                            is_pinned: false,
                            scheduled_task_id: None,
                            scheduled_task_name: None,
                            archived_at_ms: None,
                            active_watch_count: 0,
                        },
                        snapshot: TranscriptPage {
                            thread_id: "thr-legacy".into(),
                            items: Vec::new(),
                            earliest_seq: None,
                            latest_seq: None,
                            total_items: 0,
                            has_more: false,
                            has_newer: false,
                            payload_blobs: Vec::new(),
                        },
                        pending_interactions: Vec::new(),
                    },
                )
                .unwrap()),
                METHOD_GET_CAPABILITIES => Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                    host_id: hid,
                    shared_workspace_id: Some("sws-legacy".into()),
                    harnesses: vec![HarnessKind::Codex],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: Vec::new(), // Legacy host: NO context_proposals_v1, NO pinned_outputs_v1
                })
                .unwrap()),
                METHOD_LIST_CONTEXT_PROPOSALS | METHOD_LIST_PINNED_OUTPUTS => {
                    list_proposals_called_srv.fetch_add(1, Ordering::SeqCst);
                    Err((
                        404,
                        "unknown_method".into(),
                        format!("unsupported peer rpc method: {method}"),
                    ))
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *legacy_host_id_slot.lock().unwrap() = legacy_mock.host_id.clone();

    legacy_client
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: legacy_mock.host_id.clone(),
            thread_id: "thr-legacy".into(),
            shared_workspace_id: Some("sws-legacy".into()),
            tail_limit: 50,
            stream_queue_capacity: None,
        })
        .unwrap();

    let prop_supported =
        recv_matching(&legacy_client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteContextProposalsLoaded {
                host_id,
                thread_id,
                supported,
                pending_proposals,
            } if host_id == legacy_mock.host_id && thread_id == "thr-legacy" => {
                assert!(pending_proposals.is_empty());
                Some(supported)
            }
            _ => None,
        });
    assert!(!prop_supported, "legacy host must report supported=false");
    assert_eq!(
        list_proposals_called.load(Ordering::SeqCst),
        0,
        "client must gate on advertised features and never hit unknown RPCs on legacy host"
    );
}

#[test]
fn wo211b_p1_2_remote_pinned_outputs_open_pin_unpin_live_stream_and_legacy_compat() {
    let dir = wo211b_temp_dir("p1-2-pins");
    let host = spawn_peer_node(&dir, "host", None);
    let client = spawn_peer_node(&dir, "client", None);
    mutually_pair(&host, &client);

    let (project_id, sws_id) = open_shared_workspace(&host, &dir.join("ws"), "sws-p1-2");
    set_peer_grant(
        &host,
        &client.host_id,
        0,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );
    let thread_id = create_host_thread(&host, &project_id, "Remote Pinned Outputs Thread");

    // Seed 3 transcript items + pin item 2 on host.
    let (seq2, seq3) = {
        let mut db = WorkbenchDb::open(&host.db_path).expect("open host sqlite");
        let now = unix_epoch_ms();
        let _s1 = db
            .append_transcript_item(
                &thread_id,
                &TranscriptItem::user("u-1", "总结结论", "10:00"),
                now,
            )
            .unwrap();
        let s2 = db
            .append_transcript_item(
                &thread_id,
                &TranscriptItem::assistant("a-2", "第一条置顶结论", "10:01", false),
                now + 1,
            )
            .unwrap();
        let s3 = db
            .append_transcript_item(
                &thread_id,
                &TranscriptItem::assistant("a-3", "第二条置顶结论", "10:02", false),
                now + 2,
            )
            .unwrap();
        db.pin_thread_output(&thread_id, "a-2", s2, "第一条置顶结论", now + 3)
            .unwrap();
        (s2, s3)
    };

    // 1. Desktop opens remote thread -> receives RemotePinnedOutputsLoaded with seq2.
    client
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            tail_limit: 50,
            stream_queue_capacity: None,
        })
        .unwrap();

    let loaded_pins = recv_matching(&client.handle, Duration::from_secs(6), |ev| match ev {
        CoreEvent::RemotePinnedOutputsLoaded {
            host_id,
            thread_id: tid,
            supported,
            pinned_outputs,
        } if host_id == host.host_id && tid == thread_id => {
            assert!(supported);
            Some(pinned_outputs)
        }
        _ => None,
    });
    assert_eq!(loaded_pins.len(), 1);
    assert_eq!(loaded_pins[0].item_id, "a-2");
    assert_eq!(loaded_pins[0].item_seq, seq2);

    // 2. Desktop pins a-3 via SetRemotePinnedOutput -> RemotePinnedOutputsUpdated with [a-2, a-3].
    client
        .handle
        .try_send(UiCommand::SetRemotePinnedOutput {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            action: RemotePinnedOutputAction::Pin {
                item_id: "a-3".into(),
                item_seq: seq3,
                preview_text: "第二条置顶结论".into(),
            },
        })
        .unwrap();

    let after_pin = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePinnedOutputsUpdated {
            host_id,
            thread_id: tid,
            pinned_outputs,
        } if host_id == host.host_id && tid == thread_id => Some(pinned_outputs),
        _ => None,
    });
    assert_eq!(after_pin.len(), 2);
    assert_eq!(after_pin[0].item_id, "a-2");
    assert_eq!(after_pin[1].item_id, "a-3");

    // 3. Host locally unpins a-2 -> Desktop receives live push `PinnedOutputsUpdated` with only [a-3]!
    host.handle
        .try_send(UiCommand::UnpinThreadOutput {
            thread_id: thread_id.clone(),
            item_id: "a-2".into(),
        })
        .unwrap();

    let pushed_pins = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadUpdated {
            host_id,
            thread_id: tid,
            update: RemoteThreadViewUpdate::PinnedOutputsUpdated { pinned_outputs, .. },
            ..
        } if host_id == host.host_id && tid == thread_id && pinned_outputs.len() == 1 => {
            Some(pinned_outputs)
        }
        _ => None,
    });
    assert_eq!(pushed_pins[0].item_id, "a-3");

    // 4. Desktop clears all remote pinned outputs -> empty list persisted on host!
    client
        .handle
        .try_send(UiCommand::SetRemotePinnedOutput {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            action: RemotePinnedOutputAction::Clear,
        })
        .unwrap();
    let after_clear = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePinnedOutputsUpdated {
            host_id,
            thread_id: tid,
            pinned_outputs,
        } if host_id == host.host_id && tid == thread_id => Some(pinned_outputs),
        _ => None,
    });
    assert!(after_clear.is_empty());

    // 5. Legacy host omitting `pinned_outputs_v1`: LoadRemotePinnedOutputs yields supported=false, no error.
    let legacy_hid_slot = Arc::new(Mutex::new(String::new()));
    let legacy_hid_srv = Arc::clone(&legacy_hid_slot);
    let (legacy_client, legacy_mock) =
        spawn_client_and_mock_server(&dir, "legacy-p1-2", move |method, _params| {
            let hid = legacy_hid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                    host_id: hid,
                    shared_workspace_id: Some("sws-legacy".into()),
                    harnesses: vec![HarnessKind::Codex],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: vec![FEATURE_CONTEXT_PROPOSALS_V1.into()], // NO pinned_outputs_v1
                })
                .unwrap()),
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *legacy_hid_slot.lock().unwrap() = legacy_mock.host_id.clone();

    legacy_client
        .handle
        .try_send(UiCommand::LoadRemotePinnedOutputs {
            host_id: legacy_mock.host_id.clone(),
            thread_id: "thr-legacy".into(),
            shared_workspace_id: Some("sws-legacy".into()),
        })
        .unwrap();
    let (supported, pins) =
        recv_matching(&legacy_client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemotePinnedOutputsLoaded {
                host_id,
                thread_id,
                supported,
                pinned_outputs,
            } if host_id == legacy_mock.host_id && thread_id == "thr-legacy" => {
                Some((supported, pinned_outputs))
            }
            _ => None,
        });
    assert!(!supported);
    assert!(pins.is_empty());
}

#[test]
fn wo211b_p1_3_live_catalog_refresh_passes_refresh_true_and_legacy_fallback() {
    let dir = wo211b_temp_dir("p1-3-refresh");

    // 1. Modern host receives `refresh: true` on the wire and returns refreshed model list.
    let observed_refresh_flags = Arc::new(Mutex::new(Vec::<Option<bool>>::new()));
    let obs_srv = Arc::clone(&observed_refresh_flags);
    let hid_slot = Arc::new(Mutex::new(String::new()));
    let hid_srv = Arc::clone(&hid_slot);

    let (client, modern_mock) =
        spawn_client_and_mock_server(&dir, "modern-refresh", move |method, params| {
            let hid = hid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => {
                    let flag = params.get("refresh").and_then(|v| v.as_bool());
                    obs_srv.lock().unwrap().push(flag);
                    let mut models = BTreeMap::new();
                    models.insert(
                        HarnessKind::Codex,
                        vec![if flag == Some(true) {
                            "gpt-5.4-refreshed".into()
                        } else {
                            "gpt-5.4-cached".into()
                        }],
                    );
                    Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                        host_id: hid,
                        shared_workspace_id: None,
                        harnesses: vec![HarnessKind::Codex],
                        models_by_harness: models,
                        capabilities: PeerCapabilities::all(),
                        features: vec![FEATURE_REMOTE_STEER_V1.into()],
                    })
                    .unwrap())
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *hid_slot.lock().unwrap() = modern_mock.host_id.clone();

    client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: modern_mock.host_id.clone(),
            shared_workspace_id: None,
            refresh: true,
        })
        .unwrap();

    let caps = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteCapabilitiesLoaded(capabilities)
            if capabilities.host_id == modern_mock.host_id =>
        {
            Some(capabilities)
        }
        _ => None,
    });
    assert_eq!(
        observed_refresh_flags.lock().unwrap().as_slice(),
        &[Some(true)]
    );
    assert_eq!(
        caps.models_by_harness[&HarnessKind::Codex][0],
        "gpt-5.4-refreshed"
    );

    // 2. Legacy host with `deny_unknown_fields` rejecting `refresh` falls back cleanly to omitting `refresh`.
    let legacy_calls = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let legacy_calls_srv = Arc::clone(&legacy_calls);
    let lhid_slot = Arc::new(Mutex::new(String::new()));
    let lhid_srv = Arc::clone(&lhid_slot);

    let (legacy_client, legacy_mock) =
        spawn_client_and_mock_server(&dir, "legacy-refresh", move |method, params| {
            let hid = lhid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => {
                    legacy_calls_srv.lock().unwrap().push(params.clone());
                    if params.get("refresh").is_some() {
                        return Err((
                            400,
                            "invalid_payload".into(),
                            "unknown field `refresh`, expected `shared_workspace_id`".into(),
                        ));
                    }
                    Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                        host_id: hid,
                        shared_workspace_id: None,
                        harnesses: vec![HarnessKind::Codex],
                        models_by_harness: BTreeMap::new(),
                        capabilities: PeerCapabilities::all(),
                        features: Vec::new(),
                    })
                    .unwrap())
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *lhid_slot.lock().unwrap() = legacy_mock.host_id.clone();

    legacy_client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: legacy_mock.host_id.clone(),
            shared_workspace_id: None,
            refresh: true,
        })
        .unwrap();

    let legacy_caps = recv_matching(&legacy_client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteCapabilitiesLoaded(capabilities)
            if capabilities.host_id == legacy_mock.host_id =>
        {
            Some(capabilities)
        }
        _ => None,
    });
    assert_eq!(legacy_caps.harnesses, vec![HarnessKind::Codex]);
    let calls = legacy_calls.lock().unwrap();
    assert_eq!(calls.len(), 2, "must retry once without refresh field");
    assert_eq!(calls[0].get("refresh"), Some(&json!(true)));
    assert_eq!(calls[1].get("refresh"), None);
}

#[test]
fn wo211b_p1_3_remote_steer_wire_compat_feature_flag_and_legacy_rejection() {
    // 1. Wire compatibility: `steer: false` MUST be omitted from JSON; `steer: true` serialized!
    let base = RemoteThreadSendParams {
        shared_workspace_id: Some("sws-1".into()),
        thread_id: "thr-1".into(),
        message: "hello".into(),
        references: Vec::new(),
        annotations: Vec::new(),
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
        steer: false,
    };
    let val_false = serde_json::to_value(&base).unwrap();
    assert!(
        val_false.get("steer").is_none(),
        "steer=false must be omitted for legacy deny_unknown_fields hosts: {val_false}"
    );
    let mut steered = base.clone();
    steered.steer = true;
    let val_true = serde_json::to_value(&steered).unwrap();
    assert_eq!(val_true.get("steer"), Some(&json!(true)));

    // 2. Real paired hosts: capability advertisement + 403 when `!allow_steer` + steer acceptance on running turn!
    let dir = wo211b_temp_dir("p1-3-steer");
    let captured_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_clone = Arc::clone(&captured_prompts);
    let codex_factory: CodexClientFactory = Arc::new(move || {
        let cap = Arc::clone(&cap_clone);
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                        "thread/start" | "thread/resume" => {
                            if let Some(id) = id {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "thread": { "id": "native-steer-1" } }
                                    }),
                                );
                            }
                        }
                        "turn/start" => {
                            let text = msg
                                .pointer("/params/input/0/text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            cap.lock().unwrap().push(text);
                            if let Some(id) = id {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "turn": { "id": "turn-1" } }
                                    }),
                                );
                            }
                        }
                        "turn/steer" => {
                            let text = msg
                                .pointer("/params/input/0/text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            cap.lock().unwrap().push(format!("STEER:{text}"));
                            if let Some(id) = id {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                        _ => {
                            if let Some(id) = id {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let host = spawn_peer_node(&dir, "host", Some(codex_factory));
    let client = spawn_peer_node(&dir, "client", None);
    mutually_pair(&host, &client);
    let (project_id, sws_id) = open_shared_workspace(&host, &dir.join("ws"), "sws-steer");
    let thread_id = create_host_thread(&host, &project_id, "Steer Thread");

    // 2a. Grant with `allow_send=true, allow_steer=false`: MUST NOT advertise `remote_steer_v1` and MUST reject `steer: true`!
    let mut no_steer_caps = PeerCapabilities::all();
    no_steer_caps.allow_steer = false;
    set_peer_grant(&host, &client.host_id, 0, false, &[&sws_id], no_steer_caps);

    client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: host.host_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            refresh: false,
        })
        .unwrap();
    let caps_no_steer = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteCapabilitiesLoaded(capabilities)
            if capabilities.host_id == host.host_id =>
        {
            Some(capabilities)
        }
        _ => None,
    });
    assert!(
        !caps_no_steer
            .features
            .iter()
            .any(|f| f == FEATURE_REMOTE_STEER_V1),
        "remote_steer_v1 must NOT be advertised when allow_steer=false"
    );

    client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "blocked steer".into(),
            references: Vec::new(),
            steer: true,
            draft_key: format!("remote_thread::{}::{thread_id}", host.host_id),
            draft_version: 1,
            submission_id: "sub-steer-denied".into(),
        })
        .unwrap();
    let denied_msg = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePromptFailed {
            submission_id,
            message,
            ..
        } if submission_id == "sub-steer-denied" => Some(message),
        _ => None,
    });
    assert!(
        denied_msg.contains("403") || denied_msg.contains("steer") || denied_msg.contains("权限"),
        "expected explicit permission rejection for allow_steer=false, got: {denied_msg}"
    );

    // 2b. Upgrade grant to `allow_steer=true`: MUST advertise `remote_steer_v1` & route `steer: true` through live turn steer!
    set_peer_grant(
        &host,
        &client.host_id,
        1,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );
    client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: host.host_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            refresh: false,
        })
        .unwrap();
    let caps_with_steer = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteCapabilitiesLoaded(capabilities)
            if capabilities.host_id == host.host_id =>
        {
            Some(capabilities)
        }
        _ => None,
    });
    assert!(
        caps_with_steer
            .features
            .iter()
            .any(|f| f == FEATURE_REMOTE_STEER_V1),
        "remote_steer_v1 must be advertised when allow_send && allow_steer"
    );

    // Start a running turn first (`steer: false`), then steer it (`steer: true`).
    client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "initial running turn".into(),
            references: Vec::new(),
            steer: false,
            draft_key: format!("remote_thread::{}::{thread_id}", host.host_id),
            draft_version: 2,
            submission_id: "sub-initial".into(),
        })
        .unwrap();
    recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePromptSubmitted { submission_id, .. } if submission_id == "sub-initial" => {
            Some(())
        }
        _ => None,
    });

    let wait_start = Instant::now();
    while wait_start.elapsed() < Duration::from_secs(3) {
        if !captured_prompts.lock().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }

    client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "urgent mid-turn steer".into(),
            references: Vec::new(),
            steer: true,
            draft_key: format!("remote_thread::{}::{thread_id}", host.host_id),
            draft_version: 3,
            submission_id: "sub-steer-ok".into(),
        })
        .unwrap();
    recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePromptSubmitted { submission_id, .. }
            if submission_id == "sub-steer-ok" =>
        {
            Some(())
        }
        _ => None,
    });

    // 3. Legacy host WITHOUT `remote_steer_v1`: `SendRemoteThreadPrompt { steer: true }` MUST fail explicitly
    //    and NEVER invoke `thread_send` silently!
    let legacy_send_calls = Arc::new(AtomicUsize::new(0));
    let legacy_send_calls_srv = Arc::clone(&legacy_send_calls);
    let lhid_slot = Arc::new(Mutex::new(String::new()));
    let lhid_srv = Arc::clone(&lhid_slot);

    let (legacy_client, legacy_mock) =
        spawn_client_and_mock_server(&dir, "legacy-steer", move |method, _params| {
            let hid = lhid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                    host_id: hid,
                    shared_workspace_id: Some("sws-legacy".into()),
                    harnesses: vec![HarnessKind::Codex],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: Vec::new(), // Legacy host: NO remote_steer_v1
                })
                .unwrap()),
                METHOD_THREAD_SEND => {
                    legacy_send_calls_srv.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({ "ok": true }))
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *lhid_slot.lock().unwrap() = legacy_mock.host_id.clone();

    legacy_client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: legacy_mock.host_id.clone(),
            thread_id: "thr-legacy".into(),
            shared_workspace_id: Some("sws-legacy".into()),
            content: "do not silently drop steer".into(),
            references: Vec::new(),
            steer: true,
            draft_key: format!("remote_thread::{}::thr-legacy", legacy_mock.host_id),
            draft_version: 1,
            submission_id: "sub-legacy-steer".into(),
        })
        .unwrap();

    let legacy_err = recv_matching(&legacy_client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePromptFailed {
            submission_id,
            message,
            ..
        } if submission_id == "sub-legacy-steer" => Some(message),
        _ => None,
    });
    assert!(
        legacy_err.contains("remote_steer_unsupported") || legacy_err.contains("501"),
        "expected explicit 501 remote_steer_unsupported error, got: {legacy_err}"
    );
    assert_eq!(
        legacy_send_calls.load(Ordering::SeqCst),
        0,
        "legacy host lacking remote_steer_v1 must NEVER receive a silently downgraded thread_send"
    );
}

#[test]
fn wo211b_p1_4_remote_new_thread_draft_slash_isolation_and_remote_item_seq_resolution() {
    let mut store = WorkbenchStore::empty_state();
    let local_skills = vec![SlashSkillEntry {
        name: "local-secret-skill".into(),
        description: "Local workspace skill".into(),
        source: SlashSkillSource::Workspace,
        skill_md_path: Some("C:/local/skills/secret/SKILL.md".into()),
    }];

    // Enter a remote new-thread draft (`active_remote_thread` is `None`, `remote_new_thread_draft` is `Some`).
    store.remote_new_thread_draft = Some(RemoteNewThreadDraft {
        host_id: "host-remote-1".into(),
        host_display_name: "Build-Box".into(),
        shared_workspace_id: "sws-1".into(),
        workspace_name: "repo".into(),
        harness: HarnessKind::Agy,
        model_id: Some("gemini-3-pro".into()),
        thinking_level: ThinkingLevel::Medium,
        permission_mode: None,
    });
    assert!(store.active_remote_thread.is_none());
    assert!(store.is_remote_composer_target());

    // Slash menu projection MUST treat remote new-thread draft as remote -> zero local skills & zero local agy commands!
    let menu = store.build_unified_slash_menu_projection("", &local_skills, false, false);
    assert!(
        menu.skills.is_empty(),
        "remote new-thread draft must not leak local skills: {:?}",
        menu.skills
    );
    assert!(
        menu.agy_commands.is_empty(),
        "remote new-thread draft must not leak local agy slash commands: {:?}",
        menu.agy_commands
    );

    // Remote thread authoritative `item_seq` resolution (even with unloaded older pages so raw_ix+1 != item_seq)
    // plus remote pinned outputs cache lifecycle!
    let remote_summary = RemoteThreadSummary {
        host_id: "host-remote-1".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-42".into(),
        title: "Remote Seq Thread".into(),
        harness: HarnessKind::Codex,
        model_id: Some("gpt-5.4".into()),
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        total_transcript_items: 50,
        parent_thread_id: None,
        delegation_request_id: None,
        delegation_phase: None,
        pending_interaction_count: 0,
        is_pinned: false,
        scheduled_task_id: None,
        scheduled_task_name: None,
        archived_at_ms: None,
        active_watch_count: 0,
    };
    let page = TranscriptPage {
        thread_id: "rthr-42".into(),
        items: vec![
            SequencedTranscriptItem {
                item_seq: 49,
                item: TranscriptItem::user("u-49", "question", "11:00"),
            },
            SequencedTranscriptItem {
                item_seq: 50,
                item: TranscriptItem::assistant("a-50", "answer", "11:01", false),
            },
        ],
        earliest_seq: Some(49),
        latest_seq: Some(50),
        total_items: 50,
        has_more: true,
        has_newer: false,
        payload_blobs: Vec::new(),
    };
    store.apply_remote_thread_opened("host-remote-1".into(), remote_summary, page, 50);
    let remote_thread = store.active_display_thread().unwrap().clone();
    assert_eq!(store.item_seq_for_loaded_index(&remote_thread, 0), Some(49));
    assert_eq!(store.item_seq_for_loaded_index(&remote_thread, 1), Some(50));

    let remote_key = store.active_pinned_outputs_key().expect("remote pin key");
    store.apply_remote_pinned_outputs_updated(
        "host-remote-1",
        "rthr-42",
        vec![ThreadPinnedOutput {
            thread_id: "rthr-42".into(),
            item_id: "a-50".into(),
            item_seq: 50,
            preview_text: "answer".into(),
            pinned_at_ms: 1234,
        }],
    );
    assert_eq!(store.active_display_pinned_outputs().len(), 1);
    assert!(store.active_display_is_output_pinned("a-50"));
    assert!(!store.active_display_is_output_pinned("u-49"));

    // Closing the remote thread must evict its pinned outputs cache entry.
    store.apply_remote_thread_closed("host-remote-1", "rthr-42");
    assert!(store.pinned_outputs_for(&remote_key).is_empty());
}
