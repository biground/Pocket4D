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
    FEATURE_CONTEXT_PROPOSALS_V1, FEATURE_PINNED_OUTPUTS_V1, FEATURE_REMOTE_STEER_V1,
    HostIdentity, LivePeerTrustStore, METHOD_GET_CAPABILITIES, METHOD_LIST_CONTEXT_PROPOSALS,
    METHOD_LIST_PINNED_OUTPUTS, METHOD_SUBSCRIBE_THREAD_VIEW, METHOD_THREAD_SEND,
    METHOD_THREAD_TRANSCRIPT_SNAPSHOT, PairedPeerRecord, PeerCapabilities, PeerGrantDraft,
    PeerMtlsAcceptor, PeerPushEvent, PeerRpcFrame, RemoteCapabilitiesResponse,
    RemoteContextProposalDecision, RemoteListContextProposalsResponse, RemotePinnedOutputAction,
    RemotePinnedOutputsResponse, RemoteResyncReason, RemoteThreadSendParams, RemoteThreadSummary,
    RemoteThreadViewUpdate, SubscribeThreadViewResponse, TrustedPeer, read_rpc_frame,
    write_rpc_frame,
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
                    ..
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
            view_generation: None,
            request_seq: 0,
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
                ..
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
            ..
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
            operation_id: "op-pin-a3".into(),
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            action: RemotePinnedOutputAction::Pin {
                item_id: "a-3".into(),
                item_seq: seq3,
                preview_text: "第二条置顶结论".into(),
            },
            view_generation: None,
            request_seq: 0,
        })
        .unwrap();

    let after_pin = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePinnedOutputsUpdated {
            host_id,
            thread_id: tid,
            pinned_outputs,
            ..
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
            operation_id: "op-clear-all".into(),
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            action: RemotePinnedOutputAction::Clear,
            view_generation: None,
            request_seq: 0,
        })
        .unwrap();
    let after_clear = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePinnedOutputsUpdated {
            host_id,
            thread_id: tid,
            pinned_outputs,
            ..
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
            view_generation: None,
            request_seq: 0,
        })
        .unwrap();
    let (supported, pins) =
        recv_matching(&legacy_client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemotePinnedOutputsLoaded {
                host_id,
                thread_id,
                supported,
                pinned_outputs,
                ..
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
        CoreEvent::RemoteCapabilitiesLoaded { capabilities, .. }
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
        CoreEvent::RemoteCapabilitiesLoaded { capabilities, .. }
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
        CoreEvent::RemoteCapabilitiesLoaded { capabilities, .. }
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
        CoreEvent::RemoteCapabilitiesLoaded { capabilities, .. }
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

    // Wait until host actually confirms `turn/start` (`ThreadStateUpdated(Running)`) so
    // `active_turns` has confirmed `turn_id = "turn-1"` before testing explicit `steer: true`.
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });
    assert!(
        captured_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "initial running turn"),
        "normal send must execute turn/start, got: {:?}",
        *captured_prompts.lock().unwrap()
    );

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
    let steer_wait = Instant::now();
    while steer_wait.elapsed() < Duration::from_secs(3) {
        if captured_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "STEER:urgent mid-turn steer")
        {
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        captured_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "STEER:urgent mid-turn steer"),
        "explicit steer:true MUST execute underlying turn/steer, got: {:?}",
        *captured_prompts.lock().unwrap()
    );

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

#[test]
fn wo211b_p1_01_host_steer_intent_turn_ended_permission_and_caps_probe_failure() {
    let dir = wo211b_temp_dir("p1-01-steer-truth");
    let captured_ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_clone = Arc::clone(&captured_ops);
    let (complete_tx, complete_rx) = std::sync::mpsc::channel::<()>();
    let complete_rx = Arc::new(Mutex::new(Some(complete_rx)));
    let complete_rx_factory = Arc::clone(&complete_rx);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let cap = Arc::clone(&cap_clone);
        let finish_rx = complete_rx_factory.lock().unwrap().take();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let writer = Arc::new(Mutex::new(s2c_write));
        let writer_for_complete = Arc::clone(&writer);
        if let Some(rx) = finish_rx {
            thread::spawn(move || {
                if rx.recv().is_ok() {
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": {
                            "threadId": "native-p1-01",
                            "turn": { "id": "turn-p1-01", "status": "completed" }
                        }
                    });
                    let mut w = writer_for_complete.lock().unwrap();
                    let _ = w.write_all(serde_json::to_string(&notif).unwrap().as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                }
            });
        }
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut guard = w.lock().unwrap();
                let _ = guard.write_all(s.as_bytes());
                let _ = guard.write_all(b"\n");
                let _ = guard.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                send(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                        "thread/start" | "thread/resume" => {
                            if let Some(id) = id {
                                send(
                                    &writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "thread": { "id": "native-p1-01" } }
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
                            cap.lock().unwrap().push(format!("START:{text}"));
                            if let Some(id) = id {
                                send(
                                    &writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "turn": { "id": "turn-p1-01" } }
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
                                send(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                        _ => {
                            if let Some(id) = id {
                                send(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let host = spawn_peer_node(&dir, "host-p1-01", Some(codex_factory));
    let client = spawn_peer_node(&dir, "client-p1-01", None);
    mutually_pair(&host, &client);
    let (project_id, sws_id) = open_shared_workspace(&host, &dir.join("ws-p1-01"), "sws-p1-01");
    let thread_id = create_host_thread(&host, &project_id, "P1-01 Steer Semantics");

    // Helper: connect a direct mTLS PeerRpcClient from `client` to `host` to inspect exact JSON replies.
    let client_identity = HostIdentity::load_or_generate(&dir.join("client-p1-01").join("peer_identity")).unwrap();
    let host_identity = HostIdentity::load_or_generate(&dir.join("host-p1-01").join("peer_identity")).unwrap();
    let trust = Arc::new(LivePeerTrustStore::new());
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: "host-p1-01".into(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = crate::peer::PeerMtlsConnector::new(client_identity, trust);
    let host_endpoint = host.listen_addr.to_string();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. Grant with allow_steer=true: sending `steer: true` on an IDLE thread MUST return 409 no_active_turn!
    set_peer_grant(
        &host,
        &client.host_id,
        0,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );
    let idle_steer_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "steer while idle".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap_err()
    });
    assert_eq!(
        idle_steer_err.status_code, 409,
        "steer:true on idle thread must reject with 409, got: {idle_steer_err:?}"
    );
    assert_eq!(idle_steer_err.code, "no_active_turn");
    assert!(
        captured_ops.lock().unwrap().is_empty(),
        "rejected idle steer must NOT launch a turn"
    );

    // 2. Normal `steer: false` starts a turn and returns `steered: false`!
    let normal_resp = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "normal turn 1".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: false,
        })
        .await
        .unwrap()
    });
    assert_eq!(normal_resp.get("steered"), Some(&json!(false)));
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });
    assert_eq!(*captured_ops.lock().unwrap(), vec!["START:normal turn 1"]);

    // 3. Downgrade grant to `allow_steer=false` while turn is running: normal `steer: false` MUST NOT auto-steer!
    let mut no_steer = PeerCapabilities::all();
    no_steer.allow_steer = false;
    set_peer_grant(&host, &client.host_id, 1, false, &[&sws_id], no_steer);
    let forbid_auto_steer_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "unauthorized auto steer attempt".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: false,
        })
        .await
        .unwrap_err()
    });
    assert_eq!(forbid_auto_steer_err.status_code, 403);
    assert_eq!(forbid_auto_steer_err.code, "permission_denied");
    assert_eq!(
        *captured_ops.lock().unwrap(),
        vec!["START:normal turn 1"],
        "normal send without allow_steer must NEVER auto-steer a running turn"
    );

    // 4. Restore `allow_steer=true`: explicit `steer: true` executes real `turn/steer` and returns `steered: true`!
    set_peer_grant(
        &host,
        &client.host_id,
        2,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );
    let steer_resp = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "explicit mid-turn steer".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap()
    });
    assert_eq!(steer_resp.get("steered"), Some(&json!(true)));
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if captured_ops
            .lock()
            .unwrap()
            .iter()
            .any(|op| op == "STEER:explicit mid-turn steer")
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        *captured_ops.lock().unwrap(),
        vec!["START:normal turn 1", "STEER:explicit mid-turn steer"]
    );

    // 5. Complete the running turn -> subsequent `steer: true` MUST return 409 no_active_turn (not fake steered:true)!
    complete_tx.send(()).unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Completed,
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });
    let after_end_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "late steer after turn completed".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap_err()
    });
    assert_eq!(after_end_err.status_code, 409);
    assert_eq!(after_end_err.code, "no_active_turn");
    assert_eq!(
        *captured_ops.lock().unwrap(),
        vec!["START:normal turn 1", "STEER:explicit mid-turn steer"]
    );

    // 6. Client-side: when `get_capabilities` returns an error (500 / transient failure) during
    //    `steer: true`, client MUST NOT swallow it via `.ok()` and MUST fail without calling `thread_send`!
    let send_calls = Arc::new(AtomicUsize::new(0));
    let send_calls_srv = Arc::clone(&send_calls);
    let (probe_err_client, probe_err_mock) =
        spawn_client_and_mock_server(&dir, "caps-probe-err", move |method, _params| match method {
            METHOD_GET_CAPABILITIES => Err((
                500,
                "internal_error".into(),
                "simulated capabilities probe failure".into(),
            )),
            METHOD_THREAD_SEND => {
                send_calls_srv.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "ok": true, "steered": true }))
            }
            other => Err((404, "unknown_method".into(), other.to_string())),
        });
    probe_err_client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: probe_err_mock.host_id.clone(),
            thread_id: "thr-probe-err".into(),
            shared_workspace_id: Some("sws-probe".into()),
            content: "preserve my draft on caps failure".into(),
            references: Vec::new(),
            steer: true,
            draft_key: format!("remote_thread::{}::thr-probe-err", probe_err_mock.host_id),
            draft_version: 1,
            submission_id: "sub-caps-probe-fail".into(),
        })
        .unwrap();
    let failed_msg = recv_matching(
        &probe_err_client.handle,
        Duration::from_secs(5),
        |ev| match ev {
            CoreEvent::RemotePromptFailed {
                submission_id,
                message,
                ..
            } if submission_id == "sub-caps-probe-fail" => Some(message),
            _ => None,
        },
    );
    assert!(
        failed_msg.contains("simulated capabilities probe failure")
            || failed_msg.contains("remote_steer_v1"),
        "expected explicit capabilities probe failure message, got: {failed_msg}"
    );
    assert_eq!(
        send_calls.load(Ordering::SeqCst),
        0,
        "client must NOT swallow get_capabilities errors or invoke thread_send when steer capability is unconfirmed"
    );
}

/// Spawns a real-mTLS mock server supporting both RPC handling AND server-initiated push events
/// on the active subscription connection (for P1-02 `ThreadViewLagged` & P1-03 live push races).
fn spawn_client_and_push_mock_server<F>(
    dir: &Path,
    tag: &str,
    handler: F,
) -> (
    Wo211bPeerNode,
    MockLegacyServer,
    tokio::sync::broadcast::Sender<PeerPushEvent>,
    Arc<AtomicUsize>,
)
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

    {
        let mut db = WorkbenchDb::open(&client_db_path).expect("open client sqlite");
        let now = unix_epoch_ms();
        db.upsert_paired_peer(&PairedPeerRecord {
            host_id: server_host_id.clone(),
            display_name: format!("push-{tag}"),
            cert_sha256: server_cert_sha,
            endpoints: vec![listen_addr.to_string()],
            relay_url: None,
            paired_at_ms: now,
            revoked: false,
            updated_at_ms: now,
        })
        .expect("seed paired peer");
    }

    let (push_tx, _) = tokio::sync::broadcast::channel::<PeerPushEvent>(32);
    let push_tx_bg = push_tx.clone();
    let connect_count = Arc::new(AtomicUsize::new(0));
    let connect_count_bg = Arc::clone(&connect_count);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handler = Arc::new(handler);

    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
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
                connect_count_bg.fetch_add(1, Ordering::SeqCst);
                let acceptor = Arc::clone(&acceptor);
                let handler = Arc::clone(&handler);
                let mut push_rx = push_tx_bg.subscribe();
                tokio::spawn(async move {
                    let Ok(authed) = acceptor.accept(tcp).await else {
                        return;
                    };
                    let (mut reader, writer) = tokio::io::split(authed);
                    let writer = Arc::new(tokio::sync::Mutex::new(writer));
                    let writer_push = Arc::clone(&writer);
                    let push_task = tokio::spawn(async move {
                        while let Ok(ev) = push_rx.recv().await {
                            let mut w = writer_push.lock().await;
                            if write_rpc_frame(&mut *w, &PeerRpcFrame::Event { event: ev })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    });
                    while let Ok(Some(frame)) = read_rpc_frame(&mut reader).await {
                        if let PeerRpcFrame::Request { id, method, params } = frame {
                            let handler_c = Arc::clone(&handler);
                            let writer_c = Arc::clone(&writer);
                            tokio::spawn(async move {
                                let res = tokio::task::spawn_blocking(move || {
                                    handler_c(&method, &params)
                                })
                                .await
                                .unwrap_or_else(|e| {
                                    Err((500, "join_error".into(), e.to_string()))
                                });
                                let resp = match res {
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
                                let mut w = writer_c.lock().await;
                                let _ = write_rpc_frame(&mut *w, &resp).await;
                            });
                        }
                    }
                    push_task.abort();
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
    (
        Wo211bPeerNode {
            handle,
            host_id,
            listen_addr: client_addr,
            db_path: client_db_path,
        },
        MockLegacyServer {
            host_id: server_host_id,
            stop,
        },
        push_tx,
        connect_count,
    )
}

#[test]
fn wo211b_p1_02_thread_view_lagged_resync_refreshes_proposals_and_pins() {
    use crate::context::{ContextProposal, ContextProposalPayload, ContextProposalStatus};

    let dir = wo211b_temp_dir("p1-02-lagged-resync");
    let hid_slot = Arc::new(Mutex::new(String::new()));
    let hid_srv = Arc::clone(&hid_slot);
    let proposals_state = Arc::new(Mutex::new(Vec::<ContextProposal>::new()));
    let props_srv = Arc::clone(&proposals_state);
    let pins_state = Arc::new(Mutex::new(Vec::<ThreadPinnedOutput>::new()));
    let pins_srv = Arc::clone(&pins_state);

    let (client, mock, push_tx, connect_count) =
        spawn_client_and_push_mock_server(&dir, "lagged", move |method, _params| {
            let hid = hid_srv.lock().unwrap().clone();
            match method {
                METHOD_SUBSCRIBE_THREAD_VIEW => Ok(serde_json::to_value(
                    SubscribeThreadViewResponse {
                        subscription_id: 77,
                        host_id: hid.clone(),
                        thread: RemoteThreadSummary {
                            host_id: hid,
                            shared_workspace_id: "sws-lag".into(),
                            thread_id: "thr-lag".into(),
                            title: "Lagged Stream Thread".into(),
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.4".into()),
                            thinking_level: None,
                            permission_mode: None,
                            state: ThreadRunState::Idle,
                            updated_label: "刚刚".into(),
                            updated_at_ms: 1000,
                            total_transcript_items: 1,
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
                            thread_id: "thr-lag".into(),
                            items: vec![SequencedTranscriptItem {
                                item_seq: 1,
                                item: TranscriptItem::user("u-1", "hi", "10:00"),
                            }],
                            earliest_seq: Some(1),
                            latest_seq: Some(1),
                            total_items: 1,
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
                    shared_workspace_id: Some("sws-lag".into()),
                    harnesses: vec![HarnessKind::Codex],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: vec![
                        FEATURE_CONTEXT_PROPOSALS_V1.into(),
                        FEATURE_PINNED_OUTPUTS_V1.into(),
                    ],
                })
                .unwrap()),
                METHOD_LIST_CONTEXT_PROPOSALS => Ok(serde_json::to_value(
                    RemoteListContextProposalsResponse {
                        host_id: hid,
                        thread_id: "thr-lag".into(),
                        pending_proposals: props_srv.lock().unwrap().clone(),
                    },
                )
                .unwrap()),
                METHOD_LIST_PINNED_OUTPUTS => {
                    Ok(serde_json::to_value(RemotePinnedOutputsResponse {
                        host_id: hid,
                        thread_id: "thr-lag".into(),
                        pinned_outputs: pins_srv.lock().unwrap().clone(),
                    })
                    .unwrap())
                }
                METHOD_THREAD_TRANSCRIPT_SNAPSHOT => Ok(serde_json::to_value(TranscriptPage {
                    thread_id: "thr-lag".into(),
                    items: vec![SequencedTranscriptItem {
                        item_seq: 2,
                        item: TranscriptItem::assistant("a-2", "caught up reply", "10:01", false),
                    }],
                    earliest_seq: Some(2),
                    latest_seq: Some(2),
                    total_items: 2,
                    has_more: false,
                    has_newer: false,
                    payload_blobs: Vec::new(),
                })
                .unwrap()),
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *hid_slot.lock().unwrap() = mock.host_id.clone();

    client
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: mock.host_id.clone(),
            thread_id: "thr-lag".into(),
            shared_workspace_id: Some("sws-lag".into()),
            tail_limit: 50,
            stream_queue_capacity: None,
        })
        .unwrap();

    // Wait for initial open + empty proposals & pins sync.
    let mut got_init_props = false;
    let mut got_init_pins = false;
    let init_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < init_deadline && (!got_init_props || !got_init_pins) {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemoteContextProposalsLoaded {
                    pending_proposals, ..
                } if pending_proposals.is_empty() => got_init_props = true,
                CoreEvent::RemotePinnedOutputsLoaded { pinned_outputs, .. }
                    if pinned_outputs.is_empty() =>
                {
                    got_init_pins = true
                }
                _ => {}
            }
        }
    }
    assert!(got_init_props && got_init_pins);
    assert_eq!(connect_count.load(Ordering::SeqCst), 1);

    // Mutate host proposals & pins while lagged events were dropped, then push `ThreadViewLagged`!
    proposals_state.lock().unwrap().push(ContextProposal {
        proposal_id: "prop-after-lag".into(),
        proposal_seq: 1,
        thread_id: "thr-lag".into(),
        project_id: "sws-lag".into(),
        source_item_id: Some("a-2".into()),
        source_item_seq: Some(2),
        payload: ContextProposalPayload::Fact {
            topic_key: "lag.resync".into(),
            fact_kind: FactKind::TaskConstraint,
            content: "补齐滞后消息后同步提案".into(),
            suggested_scope: FactScopeKind::Thread,
        },
        status: ContextProposalStatus::Pending,
        created_at_ms: 2000,
    });
    pins_state.lock().unwrap().push(ThreadPinnedOutput {
        thread_id: "thr-lag".into(),
        item_id: "a-2".into(),
        item_seq: 2,
        preview_text: "caught up reply".into(),
        pinned_at_ms: 2001,
    });

    let _ = push_tx.send(PeerPushEvent::ThreadViewLagged {
        subscription_id: 77,
        host_id: mock.host_id.clone(),
        thread_id: "thr-lag".into(),
        missed_from_seq: 2,
    });

    let mut got_resynced = false;
    let mut refreshed_prop_id = None;
    let mut refreshed_pin_id = None;
    let lag_deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < lag_deadline
        && (!got_resynced || refreshed_prop_id.is_none() || refreshed_pin_id.is_none())
    {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemoteThreadResynced {
                    reason: RemoteResyncReason::Lagged { .. },
                    ..
                } => got_resynced = true,
                CoreEvent::RemoteContextProposalsLoaded {
                    pending_proposals, ..
                } if !pending_proposals.is_empty() => {
                    refreshed_prop_id = Some(pending_proposals[0].proposal_id.clone());
                }
                CoreEvent::RemotePinnedOutputsLoaded { pinned_outputs, .. }
                    if !pinned_outputs.is_empty() =>
                {
                    refreshed_pin_id = Some(pinned_outputs[0].item_id.clone());
                }
                _ => {}
            }
        }
    }
    assert!(got_resynced, "must emit RemoteThreadResynced(Lagged)");
    assert_eq!(refreshed_prop_id.as_deref(), Some("prop-after-lag"));
    assert_eq!(refreshed_pin_id.as_deref(), Some("a-2"));
    assert_eq!(
        connect_count.load(Ordering::SeqCst),
        1,
        "ThreadViewLagged catch-up must reuse the existing subscription connection"
    );
}

#[test]
fn wo211b_p1_03_stale_independent_rpc_dropped_on_aba_close_and_newer_push() {
    use crate::context::{ContextProposal, ContextProposalPayload, ContextProposalStatus};

    let dir = wo211b_temp_dir("p1-03-stale-rpc");
    let hid_slot = Arc::new(Mutex::new(String::new()));
    let hid_srv = Arc::clone(&hid_slot);
    let sub_seq = Arc::new(AtomicU64::new(1));
    let sub_seq_srv = Arc::clone(&sub_seq);

    // Gate: when `Some((hit_tx, release_rx, stale_label))`, the NEXT `list_context_proposals` /
    // `list_pinned_outputs` blocks until `release_rx` fires and returns `stale_label`!
    type GateSlot = Arc<
        Mutex<
            Option<(
                std::sync::mpsc::Sender<()>,
                std::sync::mpsc::Receiver<()>,
                String,
            )>,
        >,
    >;
    let prop_gate: GateSlot = Arc::new(Mutex::new(None));
    let prop_gate_srv = Arc::clone(&prop_gate);
    let pin_gate: GateSlot = Arc::new(Mutex::new(None));
    let pin_gate_srv = Arc::clone(&pin_gate);
    let active_label = Arc::new(Mutex::new("fresh-init".to_string()));
    let active_label_srv = Arc::clone(&active_label);

    let make_prop = |tid: &str, id: &str| ContextProposal {
        proposal_id: id.into(),
        proposal_seq: 1,
        thread_id: tid.into(),
        project_id: "sws-aba".into(),
        source_item_id: None,
        source_item_seq: None,
        payload: ContextProposalPayload::Fact {
            topic_key: id.into(),
            fact_kind: FactKind::TaskConstraint,
            content: id.into(),
            suggested_scope: FactScopeKind::Thread,
        },
        status: ContextProposalStatus::Pending,
        created_at_ms: 1000,
    };
    let make_pin = |tid: &str, id: &str| ThreadPinnedOutput {
        thread_id: tid.into(),
        item_id: id.into(),
        item_seq: 1,
        preview_text: id.into(),
        pinned_at_ms: 1000,
    };

    let (client, mock, push_tx, _) =
        spawn_client_and_push_mock_server(&dir, "p1-03-aba", move |method, params| {
            let hid = hid_srv.lock().unwrap().clone();
            let tid = params
                .get("thread_id")
                .and_then(|v| v.as_str())
                .unwrap_or("thr-A")
                .to_string();
            match method {
                METHOD_SUBSCRIBE_THREAD_VIEW => {
                    let sid = sub_seq_srv.fetch_add(1, Ordering::SeqCst);
                    Ok(serde_json::to_value(SubscribeThreadViewResponse {
                        subscription_id: sid,
                        host_id: hid.clone(),
                        thread: RemoteThreadSummary {
                            host_id: hid,
                            shared_workspace_id: "sws-aba".into(),
                            thread_id: tid.clone(),
                            title: tid.clone(),
                            harness: HarnessKind::Codex,
                            model_id: Some("gpt-5.4".into()),
                            thinking_level: None,
                            permission_mode: None,
                            state: ThreadRunState::Idle,
                            updated_label: "刚刚".into(),
                            updated_at_ms: 1000,
                            total_transcript_items: 1,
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
                            thread_id: tid,
                            items: vec![SequencedTranscriptItem {
                                item_seq: 1,
                                item: TranscriptItem::user("u-1", "hi", "10:00"),
                            }],
                            earliest_seq: Some(1),
                            latest_seq: Some(1),
                            total_items: 1,
                            has_more: false,
                            has_newer: false,
                            payload_blobs: Vec::new(),
                        },
                        pending_interactions: Vec::new(),
                    })
                    .unwrap())
                }
                METHOD_GET_CAPABILITIES => Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                    host_id: hid,
                    shared_workspace_id: Some("sws-aba".into()),
                    harnesses: vec![HarnessKind::Codex],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: vec![
                        FEATURE_CONTEXT_PROPOSALS_V1.into(),
                        FEATURE_PINNED_OUTPUTS_V1.into(),
                    ],
                })
                .unwrap()),
                METHOD_LIST_CONTEXT_PROPOSALS => {
                    let gated = prop_gate_srv.lock().unwrap().take();
                    let label = if let Some((hit_tx, rel_rx, stale_label)) = gated {
                        let _ = hit_tx.send(());
                        let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        stale_label
                    } else {
                        active_label_srv.lock().unwrap().clone()
                    };
                    Ok(serde_json::to_value(RemoteListContextProposalsResponse {
                        host_id: hid,
                        thread_id: tid.clone(),
                        pending_proposals: vec![make_prop(&tid, &label)],
                    })
                    .unwrap())
                }
                METHOD_LIST_PINNED_OUTPUTS => {
                    let gated = pin_gate_srv.lock().unwrap().take();
                    let label = if let Some((hit_tx, rel_rx, stale_label)) = gated {
                        let _ = hit_tx.send(());
                        let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        stale_label
                    } else {
                        active_label_srv.lock().unwrap().clone()
                    };
                    Ok(serde_json::to_value(RemotePinnedOutputsResponse {
                        host_id: hid,
                        thread_id: tid.clone(),
                        pinned_outputs: vec![make_pin(&tid, &label)],
                    })
                    .unwrap())
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *hid_slot.lock().unwrap() = mock.host_id.clone();

    let open_and_sync = |tid: &str, expected_label: &str| -> (u64, u64) {
        client
            .handle
            .try_send(UiCommand::OpenRemoteThread {
                host_id: mock.host_id.clone(),
                thread_id: tid.into(),
                shared_workspace_id: Some("sws-aba".into()),
                tail_limit: 50,
                stream_queue_capacity: None,
            })
            .unwrap();
        let mut opened = None;
        let mut got_prop = false;
        let mut got_pin = false;
        let dl = Instant::now() + Duration::from_secs(6);
        while Instant::now() < dl && (opened.is_none() || !got_prop || !got_pin) {
            if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
                match seq.event {
                    CoreEvent::RemoteThreadOpened {
                        thread,
                        subscription_id,
                        view_generation,
                        ..
                    } if thread.thread_id == tid => {
                        opened = Some((subscription_id, view_generation));
                    }
                    CoreEvent::RemoteContextProposalsLoaded {
                        thread_id,
                        pending_proposals,
                        ..
                    } if thread_id == tid
                        && pending_proposals
                            .first()
                            .is_some_and(|p| p.proposal_id == expected_label) =>
                    {
                        got_prop = true;
                    }
                    CoreEvent::RemotePinnedOutputsLoaded {
                        thread_id,
                        pinned_outputs,
                        ..
                    } if thread_id == tid
                        && pinned_outputs
                            .first()
                            .is_some_and(|p| p.item_id == expected_label) =>
                    {
                        got_pin = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(got_prop && got_pin, "initial sync for {tid} timed out");
        opened.expect("RemoteThreadOpened")
    };

    // 1. A -> B -> A: late receipts from A(gen 1) MUST be dropped after reopening A(gen 3)!
    let (_sub_a1, gen_a1) = open_and_sync("thr-A", "fresh-init");
    let (p_hit_tx, p_hit_rx) = std::sync::mpsc::channel();
    let (p_rel_tx, p_rel_rx) = std::sync::mpsc::channel();
    *prop_gate.lock().unwrap() = Some((p_hit_tx, p_rel_rx, "stale-A1".into()));
    let (k_hit_tx, k_hit_rx) = std::sync::mpsc::channel();
    let (k_rel_tx, k_rel_rx) = std::sync::mpsc::channel();
    *pin_gate.lock().unwrap() = Some((k_hit_tx, k_rel_rx, "stale-A1".into()));

    client
        .handle
        .try_send(UiCommand::LoadRemoteContextProposals {
            host_id: mock.host_id.clone(),
            thread_id: "thr-A".into(),
            shared_workspace_id: Some("sws-aba".into()),
            view_generation: Some(gen_a1),
            request_seq: 1,
        })
        .unwrap();
    client
        .handle
        .try_send(UiCommand::LoadRemotePinnedOutputs {
            host_id: mock.host_id.clone(),
            thread_id: "thr-A".into(),
            shared_workspace_id: Some("sws-aba".into()),
            view_generation: Some(gen_a1),
            request_seq: 2,
        })
        .unwrap();
    p_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    k_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Switch A -> B -> A with fresh snapshot!
    *active_label.lock().unwrap() = "fresh-B".into();
    let _ = open_and_sync("thr-B", "fresh-B");
    *active_label.lock().unwrap() = "fresh-A3".into();
    let (_sub_a3, gen_a3) = open_and_sync("thr-A", "fresh-A3");
    assert!(gen_a3 > gen_a1);

    // Release blocked stale A1 receipts and assert ZERO stale events reach client!
    let _ = p_rel_tx.send(());
    let _ = k_rel_tx.send(());
    let quiet_dl = Instant::now() + Duration::from_millis(350);
    while Instant::now() < quiet_dl {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(40)) {
            match seq.event {
                CoreEvent::RemoteContextProposalsLoaded {
                    pending_proposals, ..
                } => assert!(
                    !pending_proposals
                        .iter()
                        .any(|p| p.proposal_id == "stale-A1"),
                    "stale A1 proposals must be dropped after A->B->A reopen"
                ),
                CoreEvent::RemotePinnedOutputsLoaded { pinned_outputs, .. } => assert!(
                    !pinned_outputs.iter().any(|p| p.item_id == "stale-A1"),
                    "stale A1 pins must be dropped after A->B->A reopen"
                ),
                _ => {}
            }
        }
    }

    // 2. CloseRemoteThread: late receipts arriving after close MUST be dropped!
    let (p_hit_tx, p_hit_rx) = std::sync::mpsc::channel();
    let (p_rel_tx, p_rel_rx) = std::sync::mpsc::channel();
    *prop_gate.lock().unwrap() = Some((p_hit_tx, p_rel_rx, "stale-after-close".into()));
    let (k_hit_tx, k_hit_rx) = std::sync::mpsc::channel();
    let (k_rel_tx, k_rel_rx) = std::sync::mpsc::channel();
    *pin_gate.lock().unwrap() = Some((k_hit_tx, k_rel_rx, "stale-after-close".into()));

    client
        .handle
        .try_send(UiCommand::LoadRemoteContextProposals {
            host_id: mock.host_id.clone(),
            thread_id: "thr-A".into(),
            shared_workspace_id: Some("sws-aba".into()),
            view_generation: Some(gen_a3),
            request_seq: 10,
        })
        .unwrap();
    client
        .handle
        .try_send(UiCommand::LoadRemotePinnedOutputs {
            host_id: mock.host_id.clone(),
            thread_id: "thr-A".into(),
            shared_workspace_id: Some("sws-aba".into()),
            view_generation: Some(gen_a3),
            request_seq: 11,
        })
        .unwrap();
    p_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    k_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    client.handle.try_send(UiCommand::CloseRemoteThread).unwrap();
    recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadClosed { thread_id, .. } if thread_id == "thr-A" => Some(()),
        _ => None,
    });
    let _ = p_rel_tx.send(());
    let _ = k_rel_tx.send(());
    let close_dl = Instant::now() + Duration::from_millis(350);
    while Instant::now() < close_dl {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(40)) {
            assert!(
                !matches!(
                    seq.event,
                    CoreEvent::RemoteContextProposalsLoaded { .. }
                        | CoreEvent::RemotePinnedOutputsLoaded { .. }
                ),
                "closed session must drop late receipts, got: {:?}",
                seq.event
            );
        }
    }

    // 3. Same session: older read-only query MUST NOT overwrite newer real-time push!
    *active_label.lock().unwrap() = "fresh-A4".into();
    let (sub_a4, gen_a4) = open_and_sync("thr-A", "fresh-A4");
    let (p_hit_tx, p_hit_rx) = std::sync::mpsc::channel();
    let (p_rel_tx, p_rel_rx) = std::sync::mpsc::channel();
    *prop_gate.lock().unwrap() = Some((p_hit_tx, p_rel_rx, "older-query-prop".into()));
    let (k_hit_tx, k_hit_rx) = std::sync::mpsc::channel();
    let (k_rel_tx, k_rel_rx) = std::sync::mpsc::channel();
    *pin_gate.lock().unwrap() = Some((k_hit_tx, k_rel_rx, "older-query-pin".into()));

    client
        .handle
        .try_send(UiCommand::LoadRemoteContextProposals {
            host_id: mock.host_id.clone(),
            thread_id: "thr-A".into(),
            shared_workspace_id: Some("sws-aba".into()),
            view_generation: Some(gen_a4),
            request_seq: 20,
        })
        .unwrap();
    client
        .handle
        .try_send(UiCommand::LoadRemotePinnedOutputs {
            host_id: mock.host_id.clone(),
            thread_id: "thr-A".into(),
            shared_workspace_id: Some("sws-aba".into()),
            view_generation: Some(gen_a4),
            request_seq: 21,
        })
        .unwrap();
    p_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    k_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Push newer live updates while the older read-only queries are still in flight!
    let _ = push_tx.send(PeerPushEvent::ThreadViewUpdate {
        subscription_id: sub_a4,
        host_id: mock.host_id.clone(),
        thread_id: "thr-A".into(),
        update: RemoteThreadViewUpdate::ContextProposalsUpdated {
            thread_id: "thr-A".into(),
            pending_count: 1,
            pending_proposals: vec![make_prop("thr-A", "newer-live-prop")],
        },
    });
    let _ = push_tx.send(PeerPushEvent::ThreadViewUpdate {
        subscription_id: sub_a4,
        host_id: mock.host_id.clone(),
        thread_id: "thr-A".into(),
        update: RemoteThreadViewUpdate::PinnedOutputsUpdated {
            thread_id: "thr-A".into(),
            pinned_outputs: vec![make_pin("thr-A", "newer-live-pin")],
        },
    });
    let mut got_live_prop = false;
    let mut got_live_pin = false;
    let live_dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < live_dl && (!got_live_prop || !got_live_pin) {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            if let CoreEvent::RemoteThreadUpdated { update, .. } = seq.event {
                match update {
                    RemoteThreadViewUpdate::ContextProposalsUpdated { .. } => got_live_prop = true,
                    RemoteThreadViewUpdate::PinnedOutputsUpdated { .. } => got_live_pin = true,
                    _ => {}
                }
            }
        }
    }
    assert!(got_live_prop && got_live_pin);

    // Release the older read-only queries and assert they are dropped (never emitted)!
    let _ = p_rel_tx.send(());
    let _ = k_rel_tx.send(());
    let stale_dl = Instant::now() + Duration::from_millis(350);
    while Instant::now() < stale_dl {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(40)) {
            assert!(
                !matches!(
                    seq.event,
                    CoreEvent::RemoteContextProposalsLoaded { .. }
                        | CoreEvent::RemotePinnedOutputsLoaded { .. }
                ),
                "stale read-only query must NOT overwrite newer live push, got: {:?}",
                seq.event
            );
        }
    }
}

#[test]
fn wo211b_p2_03_and_p2_04_caps_invalidation_and_remote_item_seq_index() {
    let mut store = WorkbenchStore::empty_state();
    // P2-03: workspace-level cache must be invalidated when host-level refresh arrives.
    let mut old_models = BTreeMap::new();
    old_models.insert(HarnessKind::Codex, vec!["old-model".into()]);
    store.apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
        host_id: "host-p2".into(),
        shared_workspace_id: Some("sws-1".into()),
        harnesses: vec![HarnessKind::Codex],
        models_by_harness: old_models,
        capabilities: PeerCapabilities::all(),
        features: Vec::new(),
    });
    assert_eq!(
        store
            .remote_capabilities_for("host-p2", Some("sws-1"))
            .unwrap()
            .models_by_harness
            .get(&HarnessKind::Codex),
        Some(&vec!["old-model".to_string()])
    );

    let mut fresh_models = BTreeMap::new();
    fresh_models.insert(HarnessKind::Codex, vec!["fresh-model".into()]);
    store.apply_remote_capabilities_loaded(RemoteCapabilitiesResponse {
        host_id: "host-p2".into(),
        shared_workspace_id: None,
        harnesses: vec![HarnessKind::Codex],
        models_by_harness: fresh_models,
        capabilities: PeerCapabilities::all(),
        features: vec![FEATURE_REMOTE_STEER_V1.into()],
    });
    let resolved = store
        .remote_capabilities_for("host-p2", Some("sws-1"))
        .expect("fallback to fresh host-level capabilities");
    assert_eq!(
        resolved.models_by_harness.get(&HarnessKind::Codex),
        Some(&vec!["fresh-model".to_string()])
    );
    assert!(
        resolved
            .features
            .iter()
            .any(|f| f == FEATURE_REMOTE_STEER_V1)
    );

    // P2-04: O(1) `transcript_item_seqs` stays aligned across open, append, streaming delta, resync.
    let summary = RemoteThreadSummary {
        host_id: "host-p2".into(),
        shared_workspace_id: "sws-1".into(),
        thread_id: "rthr-seq".into(),
        title: "Seq Index".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        permission_mode: None,
        state: ThreadRunState::Idle,
        updated_label: "刚刚".into(),
        updated_at_ms: 1000,
        total_transcript_items: 40,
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
    store.apply_remote_thread_opened(
        "host-p2".into(),
        summary,
        TranscriptPage {
            thread_id: "rthr-seq".into(),
            items: vec![
                SequencedTranscriptItem {
                    item_seq: 10,
                    item: TranscriptItem::user("u-10", "q1", "10:00"),
                },
                SequencedTranscriptItem {
                    item_seq: 25,
                    item: TranscriptItem::assistant("a-25", "r1", "10:01", false),
                },
            ],
            earliest_seq: Some(10),
            latest_seq: Some(25),
            total_items: 40,
            has_more: true,
            has_newer: false,
            payload_blobs: Vec::new(),
        },
        1,
    );
    store.apply_remote_thread_updated(
        "host-p2",
        "rthr-seq",
        &RemoteThreadViewUpdate::TranscriptItemAppended {
            item: Box::new(SequencedTranscriptItem {
                item_seq: 42,
                item: TranscriptItem::assistant("a-42", "r2", "10:02", false),
            }),
        },
    );
    store.apply_remote_thread_resynced(
        "host-p2",
        "rthr-seq",
        vec![SequencedTranscriptItem {
            item_seq: 5,
            item: TranscriptItem::user("u-5", "older", "09:59"),
        }],
        RemoteResyncReason::OlderHistoryPage { has_more: false },
    );
    let active = store.active_remote_thread.as_ref().unwrap();
    assert_eq!(active.transcript_item_seqs, vec![5, 10, 25, 42]);
    let thread_clone = active.thread.clone();
    assert_eq!(store.item_seq_for_loaded_index(&thread_clone, 0), Some(5));
    assert_eq!(store.item_seq_for_loaded_index(&thread_clone, 1), Some(10));
    assert_eq!(store.item_seq_for_loaded_index(&thread_clone, 2), Some(25));
    assert_eq!(store.item_seq_for_loaded_index(&thread_clone, 3), Some(42));
}

#[test]
fn wo211b_r2_p1_01_codex_require_steer_async_failure_and_compacting_never_start_new_turn() {
    let dir = wo211b_temp_dir("r2-p1-01-codex-steer");
    let captured_ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_clone = Arc::clone(&captured_ops);
    let (compact_tx, compact_rx) = std::sync::mpsc::channel::<()>();
    let compact_rx = Arc::new(Mutex::new(Some(compact_rx)));
    let compact_rx_factory = Arc::clone(&compact_rx);
    let (complete_tx, complete_rx) = std::sync::mpsc::channel::<()>();
    let complete_rx = Arc::new(Mutex::new(Some(complete_rx)));
    let complete_rx_factory = Arc::clone(&complete_rx);
    let (steer_release_tx, steer_release_rx) = std::sync::mpsc::channel::<()>();
    let steer_release_rx = Arc::new(Mutex::new(Some(steer_release_rx)));
    let steer_release_rx_factory = Arc::clone(&steer_release_rx);
    let (steer_hit_tx, steer_hit_rx) = std::sync::mpsc::channel::<()>();
    let steer_hit_tx_factory = Arc::new(Mutex::new(Some(steer_hit_tx)));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let turn_counter_factory = Arc::clone(&turn_counter);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let cap = Arc::clone(&cap_clone);
        let c_rx = compact_rx_factory.lock().unwrap().take();
        let f_rx = complete_rx_factory.lock().unwrap().take();
        let s_rel_rx = steer_release_rx_factory.lock().unwrap().take();
        let s_hit_tx = steer_hit_tx_factory.lock().unwrap().take();
        let turn_seq = Arc::clone(&turn_counter_factory);
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let writer = Arc::new(Mutex::new(s2c_write));

        let send_json = |w: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
            let s = serde_json::to_string(&val).unwrap();
            let mut guard = w.lock().unwrap();
            let _ = guard.write_all(s.as_bytes());
            let _ = guard.write_all(b"\n");
            let _ = guard.flush();
        };

        if let Some(rx) = c_rx {
            let w_compact = Arc::clone(&writer);
            thread::spawn(move || {
                if rx.recv().is_ok() {
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "item/started",
                        "params": {
                            "threadId": "native-r2-p1-01",
                            "turnId": "turn-1",
                            "item": { "id": "cmp-1", "type": "contextCompaction" }
                        }
                    });
                    let s = serde_json::to_string(&notif).unwrap();
                    let mut guard = w_compact.lock().unwrap();
                    let _ = guard.write_all(s.as_bytes());
                    let _ = guard.write_all(b"\n");
                    let _ = guard.flush();
                }
            });
        }
        if let Some(rx) = f_rx {
            let w_complete = Arc::clone(&writer);
            thread::spawn(move || {
                while rx.recv().is_ok() {
                    let cur = turn_seq.load(Ordering::SeqCst);
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": {
                            "threadId": "native-r2-p1-01",
                            "turn": { "id": format!("turn-{cur}"), "status": "completed" }
                        }
                    });
                    let s = serde_json::to_string(&notif).unwrap();
                    let mut guard = w_complete.lock().unwrap();
                    let _ = guard.write_all(s.as_bytes());
                    let _ = guard.write_all(b"\n");
                    let _ = guard.flush();
                }
            });
        }

        let turn_seq_srv = Arc::clone(&turn_counter_factory);
        let s_rel_rx = Arc::new(Mutex::new(s_rel_rx));
        let s_hit_tx = Arc::new(Mutex::new(s_hit_tx));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                send_json(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                        "thread/start" | "thread/resume" => {
                            if let Some(id) = id {
                                send_json(
                                    &writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "thread": { "id": "native-r2-p1-01" } }
                                    }),
                                );
                            }
                        }
                        "turn/start" => {
                            let n = turn_seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
                            let text = msg
                                .pointer("/params/input/0/text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            cap.lock().unwrap().push(format!("START:{text}"));
                            if let Some(id) = id {
                                send_json(
                                    &writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "turn": { "id": format!("turn-{n}") } }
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
                            if text.contains("steer-ok") {
                                let cur = turn_seq_srv.load(Ordering::SeqCst);
                                if let Some(id) = id {
                                    send_json(
                                        &writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "turnId": format!("turn-{cur}") }
                                        }),
                                    );
                                }
                            } else if text.contains("keep my codex steer draft") {
                                if let Some(id) = id {
                                    send_json(
                                        &writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": { "code": -32000, "message": "activeTurnNotSteerable: turn is not steerable" }
                                        }),
                                    );
                                }
                            } else {
                                if text.contains("race-after-complete") {
                                    if let Some(tx) = s_hit_tx.lock().unwrap().take() {
                                        let _ = tx.send(());
                                    }
                                    if let Some(rx) = s_rel_rx.lock().unwrap().take() {
                                        let _ = rx.recv_timeout(Duration::from_secs(5));
                                    }
                                }
                                if let Some(id) = id {
                                    send_json(
                                        &writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "error": { "code": -32000, "message": "no active turn (expectedTurnId mismatch)" }
                                        }),
                                    );
                                }
                            }
                        }
                        _ => {
                            if let Some(id) = id {
                                send_json(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let host = spawn_peer_node(&dir, "host-r2-p1-01", Some(codex_factory));
    let client = spawn_peer_node(&dir, "client-r2-p1-01", None);
    mutually_pair(&host, &client);
    let (project_id, sws_id) = open_shared_workspace(&host, &dir.join("ws-r2-p1-01"), "sws-r2-p1-01");
    let thread_id = create_host_thread(&host, &project_id, "R2-P1-01 Codex RequireSteer");
    set_peer_grant(
        &host,
        &client.host_id,
        0,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );

    let client_identity =
        HostIdentity::load_or_generate(&dir.join("client-r2-p1-01").join("peer_identity")).unwrap();
    let host_identity =
        HostIdentity::load_or_generate(&dir.join("host-r2-p1-01").join("peer_identity")).unwrap();
    let trust = Arc::new(LivePeerTrustStore::new());
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: "host-r2-p1-01".into(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = crate::peer::PeerMtlsConnector::new(client_identity, trust);
    let host_endpoint = host.listen_addr.to_string();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. Start Turn 1 normally.
    let _ = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "turn 1".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: false,
        })
        .await
        .unwrap()
    });
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });

    // 2a. Async `turn/steer` succeeding returns `{ ok: true, steered: true }`.
    let steer_ok_resp = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "steer-ok".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap()
    });
    assert_eq!(steer_ok_resp.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        steer_ok_resp.get("steered").and_then(|v| v.as_bool()),
        Some(true)
    );

    // 2b. Async `turn/steer` fails with `no active turn` while turn is still active ->
    //     MUST return `409 steer_failed` over Peer RPC (NOT early ok:true!), emit `CodexTurnSteer`
    //     error, and MUST NOT enqueue into deferred queue!
    let active_steer_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "steer-fail-while-active".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap_err()
    });
    assert_eq!(active_steer_err.status_code, 409);
    assert_eq!(active_steer_err.code, "steer_failed");
    assert!(
        active_steer_err.message.contains("no active turn"),
        "unexpected rpc err: {active_steer_err:?}"
    );
    let err_msg = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "CodexTurnSteer" => Some(message),
        _ => None,
    });
    assert!(err_msg.contains("no active turn"), "unexpected err: {err_msg}");

    // 2c. Client end-to-end async Codex `activeTurnNotSteerable` failure MUST trigger
    //     `RemotePromptFailed` (NEVER `RemotePromptSubmitted`) and preserve saved client draft!
    let codex_draft_key = format!("remote::{}::{thread_id}", host.host_id);
    {
        let mut db = WorkbenchDb::open(&client.db_path).unwrap();
        db.save_draft_versioned(
            Some(&codex_draft_key),
            "keep my codex steer draft",
            11,
            "[]",
            unix_epoch_ms(),
        )
        .unwrap();
    }
    client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "keep my codex steer draft".into(),
            references: Vec::new(),
            steer: true,
            draft_key: codex_draft_key.clone(),
            draft_version: 11,
            submission_id: "sub-codex-steer-fail".into(),
        })
        .unwrap();
    let mut got_codex_client_failed = false;
    let client_dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < client_dl && !got_codex_client_failed {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemotePromptSubmitted { submission_id, .. }
                    if submission_id == "sub-codex-steer-fail" =>
                {
                    panic!("async failed Codex steer must NEVER emit RemotePromptSubmitted");
                }
                CoreEvent::RemotePromptFailed {
                    submission_id,
                    message,
                    ..
                } if submission_id == "sub-codex-steer-fail" => {
                    assert!(
                        message.contains("steer_failed")
                            || message.contains("activeTurnNotSteerable"),
                        "unexpected client failure message: {message}"
                    );
                    got_codex_client_failed = true;
                }
                _ => {}
            }
        }
    }
    assert!(
        got_codex_client_failed,
        "expected RemotePromptFailed for async Codex activeTurnNotSteerable"
    );
    {
        let db = WorkbenchDb::open(&client.db_path).unwrap();
        let saved = db
            .load_draft(Some(&codex_draft_key))
            .unwrap()
            .expect("client draft must be preserved after async Codex steer failure");
        assert_eq!(saved.text, "keep my codex steer draft");
    }
    let _ = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message }
            if operation == "CodexTurnSteer" && message.contains("activeTurnNotSteerable") =>
        {
            Some(message)
        }
        _ => None,
    });

    // 3. Enter compacting state on Turn 1 -> explicit `steer: true` MUST be rejected (409) and
    //    MUST NOT enqueue into deferred queue!
    compact_tx.send(()).unwrap();
    // Wait until contextCompaction event is processed by CoreWorker.
    thread::sleep(Duration::from_millis(120));
    let compact_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "steer-during-compact".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap_err()
    });
    assert_eq!(compact_err.status_code, 409);

    // Complete Turn 1 -> assert NO deferred prompt launches a new turn!
    complete_tx.send(()).unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Completed,
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        *captured_ops.lock().unwrap(),
        vec![
            "START:turn 1",
            "STEER:steer-ok",
            "STEER:steer-fail-while-active",
            "STEER:keep my codex steer draft",
        ],
        "RequireSteer async failure & compacting rejection must NEVER queue or launch a new turn"
    );

    // 4. Race case: Turn 2 completes AFTER `turn/steer` is dispatched but BEFORE `turn/steer`
    //    returns `no active turn` (`active_turns` is already empty!) -> CoreWorker MUST NOT block
    //    while waiting for `turn/steer`, RPC MUST return `409 steer_failed`, and host MUST NOT
    //    fallback to `dispatch_codex_prompt` to launch Turn 3!
    let _ = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "turn 2".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: false,
        })
        .await
        .unwrap()
    });
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });
    let race_connector = connector.clone();
    let race_host_id = host.host_id.clone();
    let race_endpoint = host_endpoint.clone();
    let race_sws_id = sws_id.clone();
    let race_thread_id = thread_id.clone();
    let race_rpc_handle = thread::spawn(move || {
        let race_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        race_rt.block_on(async move {
            let rpc = crate::peer::PeerRpcClient::connect_tcp(
                &race_connector,
                &race_host_id,
                &race_endpoint,
            )
            .await
            .unwrap();
            rpc.thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(race_sws_id),
                thread_id: race_thread_id,
                message: "race-after-complete".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                steer: true,
            })
            .await
        })
    });
    steer_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // Finish Turn 2 while `turn/steer` is still in flight — proves CoreWorker is NOT blocked!
    complete_tx.send(()).unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Completed,
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });
    // Now release the `no active turn` reply from `turn/steer`!
    steer_release_tx.send(()).unwrap();
    let race_rpc_err = race_rpc_handle
        .join()
        .expect("race rpc thread must not panic")
        .expect_err("async Codex steer failing after turn end MUST return RPC error");
    assert_eq!(race_rpc_err.status_code, 409);
    assert_eq!(race_rpc_err.code, "steer_failed");
    assert!(
        race_rpc_err.message.contains("no active turn"),
        "unexpected race rpc err: {race_rpc_err:?}"
    );
    let race_err = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "CodexTurnSteer" => Some(message),
        _ => None,
    });
    assert!(race_err.contains("no active turn"));
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        *captured_ops.lock().unwrap(),
        vec![
            "START:turn 1",
            "STEER:steer-ok",
            "STEER:steer-fail-while-active",
            "STEER:keep my codex steer draft",
            "START:turn 2",
            "STEER:race-after-complete",
        ],
        "RequireSteer async no-active-turn reply after turn end MUST NOT launch Turn 3"
    );
    // Drop background notifier senders BEFORE `host` drops so the fake Codex server threads
    // release their `PipeWriter` clones and `CodexClient` reader thread observes clean EOF.
    drop(compact_tx);
    drop(complete_tx);
    drop(steer_release_tx);
}

#[test]
fn wo211b_r2_p1_02_pi_steer_failure_returns_rpc_error_and_preserves_client_draft() {
    let dir = wo211b_temp_dir("r2-p1-02-pi-steer-fail");
    let pi_factory: PiClientFactory = Arc::new(move |_| {
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, mut s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let cmd = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    let id = msg.get("id").cloned();
                    match cmd {
                        "get_state" => {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                json!({
                                    "type": "response",
                                    "id": id,
                                    "command": "get_state",
                                    "success": true,
                                    "data": {
                                        "sessionId": "pi-sess-r2",
                                        "sessionFile": "/tmp/pi-sess-r2.jsonl",
                                        "isStreaming": false,
                                        "isCompacting": false,
                                        "pendingMessageCount": 0,
                                        "model": { "provider": "anthropic", "id": "claude-sonnet-4", "contextWindow": 200000 }
                                    }
                                })
                            );
                        }
                        "get_available_models" => {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                json!({
                                    "type": "response",
                                    "id": id,
                                    "command": "get_available_models",
                                    "success": true,
                                    "data": {
                                        "models": [{
                                            "provider": "anthropic",
                                            "id": "claude-sonnet-4",
                                            "name": "Claude Sonnet 4",
                                            "reasoning": true,
                                            "contextWindow": 200000
                                        }]
                                    }
                                })
                            );
                        }
                        "prompt" => {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                json!({
                                    "type": "response",
                                    "id": id,
                                    "command": "prompt",
                                    "success": true,
                                    "data": {}
                                })
                            );
                            let _ = writeln!(s2c_write, "{}", json!({ "type": "agent_start" }));
                        }
                        "steer" => {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                json!({
                                    "type": "response",
                                    "id": id,
                                    "command": "steer",
                                    "success": false,
                                    "error": "simulated pi steer failure"
                                })
                            );
                        }
                        _ => {
                            let _ = writeln!(
                                s2c_write,
                                "{}",
                                json!({
                                    "type": "response",
                                    "id": id,
                                    "command": cmd,
                                    "success": true,
                                    "data": {}
                                })
                            );
                        }
                    }
                    let _ = s2c_write.flush();
                }
                line.clear();
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let host_dir = dir.join("host-pi");
    std::fs::create_dir_all(&host_dir).unwrap();
    let host_db = host_dir.join("host-pi.sqlite");
    let host_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_pi_idle_reclaim_timeout(None)
        .with_peer_identity_dir(Some(host_dir.join("peer_identity")))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let host_handle = CoreRuntime::spawn_file_with_factories(host_db.clone(), host_cfg, None, Some(pi_factory));
    let (host_id, host_addr) = recv_matching(&host_handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    let host = Wo211bPeerNode {
        handle: host_handle,
        host_id,
        listen_addr: host_addr,
        db_path: host_db,
    };
    let client = spawn_peer_node(&dir, "client-pi", None);
    mutually_pair(&host, &client);
    let (project_id, sws_id) = open_shared_workspace(&host, &dir.join("ws-pi"), "sws-pi");
    host.handle
        .try_send(UiCommand::CreateThread {
            workspace_id: project_id,
            title: "Pi Steer Failure Test".into(),
            harness: HarnessKind::Pi,
            model_id: Some("anthropic/claude-sonnet-4".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let thread_id = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread, .. } => Some(thread.id),
        _ => None,
    });
    let mut pi_allowed_models = BTreeMap::new();
    pi_allowed_models.insert(
        HarnessKind::Pi,
        vec!["anthropic/claude-sonnet-4".to_string()],
    );
    host.handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: client.host_id.clone(),
            expected_version: 0,
            draft: PeerGrantDraft {
                allow_all_workspaces: false,
                allowed_workspace_ids: vec![sws_id.clone()],
                allowed_harnesses: vec![HarnessKind::Pi],
                allowed_models: pi_allowed_models,
                capabilities: PeerCapabilities::all(),
                expires_at_ms: None,
            },
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantUpdated { grant } if grant.peer_id == client.host_id => Some(()),
        _ => None,
    });

    // 1. Start a running Pi turn via normal remote send.
    client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "start pi turn".into(),
            references: Vec::new(),
            steer: false,
            draft_key: format!("remote::{}::{thread_id}", host.host_id),
            draft_version: 1,
            submission_id: "sub-pi-start".into(),
        })
        .unwrap();
    recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePromptSubmitted { submission_id, .. }
            if submission_id == "sub-pi-start" =>
        {
            Some(())
        }
        _ => None,
    });
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });

    // 2. Direct host RPC: underlying Pi steer error MUST return 409 steer_failed (NEVER ok:true, steered:false)!
    let client_identity =
        HostIdentity::load_or_generate(&dir.join("client-pi").join("peer_identity")).unwrap();
    let host_identity = HostIdentity::load_or_generate(&host_dir.join("peer_identity")).unwrap();
    let trust = Arc::new(LivePeerTrustStore::new());
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: "host-pi".into(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = crate::peer::PeerMtlsConnector::new(client_identity, trust);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let rpc_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(
            &connector,
            &host.host_id,
            &host.listen_addr.to_string(),
        )
        .await
        .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "direct pi steer fail".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap_err()
    });
    assert_eq!(rpc_err.status_code, 409);
    assert_eq!(rpc_err.code, "steer_failed");
    assert!(rpc_err.message.contains("simulated pi steer failure"));

    // 3. Client end-to-end: pre-save draft, send `steer: true` -> MUST emit `RemotePromptFailed`,
    //    NEVER `RemotePromptSubmitted`, and preserve saved client draft intact!
    let draft_key = format!("remote::{}::{thread_id}", host.host_id);
    {
        let mut db = WorkbenchDb::open(&client.db_path).unwrap();
        db.save_draft_versioned(Some(&draft_key), "keep my pi steer draft", 7, "[]", unix_epoch_ms())
            .unwrap();
    }
    client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: host.host_id.clone(),
            thread_id: thread_id.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "keep my pi steer draft".into(),
            references: Vec::new(),
            steer: true,
            draft_key: draft_key.clone(),
            draft_version: 7,
            submission_id: "sub-pi-steer-fail".into(),
        })
        .unwrap();
    let mut got_failed = false;
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && !got_failed {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemotePromptSubmitted { submission_id, .. }
                    if submission_id == "sub-pi-steer-fail" =>
                {
                    panic!("failed Pi steer must NEVER emit RemotePromptSubmitted");
                }
                CoreEvent::RemotePromptFailed {
                    submission_id,
                    message,
                    ..
                } if submission_id == "sub-pi-steer-fail" => {
                    assert!(
                        message.contains("steer_failed") || message.contains("simulated pi steer failure"),
                        "unexpected failure message: {message}"
                    );
                    got_failed = true;
                }
                _ => {}
            }
        }
    }
    assert!(got_failed, "expected RemotePromptFailed for failed Pi steer");
    {
        let db = WorkbenchDb::open(&client.db_path).unwrap();
        let saved = db.load_draft(Some(&draft_key)).unwrap().expect("draft must be preserved");
        assert_eq!(saved.text, "keep my pi steer draft");
    }

    // 4. Client defense against buggy peer returning `{ ok: true, steered: false }`:
    let hid_slot = Arc::new(Mutex::new(String::new()));
    let hid_srv = Arc::clone(&hid_slot);
    let (def_client, def_mock) =
        spawn_client_and_mock_server(&dir, "buggy-steered-false", move |method, _params| {
            let hid = hid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                    host_id: hid,
                    shared_workspace_id: Some("sws-bug".into()),
                    harnesses: vec![HarnessKind::Pi],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: vec![FEATURE_REMOTE_STEER_V1.into()],
                })
                .unwrap()),
                METHOD_THREAD_SEND => Ok(json!({ "ok": true, "steered": false })),
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *hid_slot.lock().unwrap() = def_mock.host_id.clone();
    let def_draft_key = format!("remote::{}::thr-bug", def_mock.host_id);
    {
        let mut db = WorkbenchDb::open(&def_client.db_path).unwrap();
        db.save_draft_versioned(Some(&def_draft_key), "preserve on steered false", 3, "[]", unix_epoch_ms())
            .unwrap();
    }
    def_client
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: def_mock.host_id.clone(),
            thread_id: "thr-bug".into(),
            shared_workspace_id: Some("sws-bug".into()),
            content: "preserve on steered false".into(),
            references: Vec::new(),
            steer: true,
            draft_key: def_draft_key.clone(),
            draft_version: 3,
            submission_id: "sub-steered-false".into(),
        })
        .unwrap();
    let mut def_failed = false;
    let dl2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl2 && !def_failed {
        if let Some(seq) = def_client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemotePromptSubmitted { submission_id, .. }
                    if submission_id == "sub-steered-false" =>
                {
                    panic!("steered:false reply under steer:true must NEVER emit RemotePromptSubmitted");
                }
                CoreEvent::RemotePromptFailed { submission_id, .. }
                    if submission_id == "sub-steered-false" =>
                {
                    def_failed = true;
                }
                _ => {}
            }
        }
    }
    assert!(def_failed);
    {
        let db = WorkbenchDb::open(&def_client.db_path).unwrap();
        assert_eq!(
            db.load_draft(Some(&def_draft_key))
                .unwrap()
                .expect("draft must be preserved on steered:false")
                .text,
            "preserve on steered false"
        );
    }
}

#[test]
fn wo211b_r2_p2_01_slow_stream_extension_resync_does_not_clobber_newer_resolve_or_pin() {
    let dir = wo211b_temp_dir("r2-p2-01-slow-resync");
    let hid_slot = Arc::new(Mutex::new(String::new()));
    let hid_srv = Arc::clone(&hid_slot);

    let prop_gate: Arc<
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>, String)>>,
    > = Arc::new(Mutex::new(None));
    let prop_gate_srv = Arc::clone(&prop_gate);
    let pin_gate: Arc<
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>, String)>>,
    > = Arc::new(Mutex::new(None));
    let pin_gate_srv = Arc::clone(&pin_gate);

    let make_prop = |tid: &str, pid: &str| crate::context::ContextProposal {
        proposal_id: pid.into(),
        proposal_seq: 1,
        thread_id: tid.into(),
        project_id: "sws-r2".into(),
        source_item_id: None,
        source_item_seq: None,
        payload: crate::context::ContextProposalPayload::Fact {
            topic_key: pid.into(),
            fact_kind: crate::context::FactKind::TaskConstraint,
            content: pid.into(),
            suggested_scope: crate::context::FactScopeKind::Thread,
        },
        status: crate::context::ContextProposalStatus::Pending,
        created_at_ms: 1000,
    };
    let make_pin = |tid: &str, iid: &str| crate::model::ThreadPinnedOutput {
        thread_id: tid.into(),
        item_id: iid.into(),
        item_seq: 1,
        preview_text: iid.into(),
        pinned_at_ms: 1000,
    };

    let (client, mock, push_tx, _conn) =
        spawn_client_and_push_mock_server(&dir, "r2-p2-01", move |method, params| {
            let hid = hid_srv.lock().unwrap().clone();
            match method {
                METHOD_SUBSCRIBE_THREAD_VIEW => Ok(serde_json::to_value(
                    SubscribeThreadViewResponse {
                        subscription_id: 11,
                        host_id: hid.clone(),
                        thread: RemoteThreadSummary {
                            host_id: hid,
                            shared_workspace_id: "sws-r2".into(),
                            thread_id: "thr-resync".into(),
                            title: "Resync Race".into(),
                            harness: HarnessKind::Codex,
                            model_id: None,
                            thinking_level: None,
                            permission_mode: None,
                            state: ThreadRunState::Idle,
                            updated_label: "刚刚".into(),
                            updated_at_ms: 1000,
                            total_transcript_items: 1,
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
                            thread_id: "thr-resync".into(),
                            items: vec![SequencedTranscriptItem {
                                item_seq: 1,
                                item: TranscriptItem::user("u-1", "hi", "10:00"),
                            }],
                            earliest_seq: Some(1),
                            latest_seq: Some(1),
                            total_items: 1,
                            has_more: false,
                            has_newer: false,
                            payload_blobs: Vec::new(),
                        },
                        pending_interactions: Vec::new(),
                    },
                )
                .unwrap()),
                METHOD_THREAD_TRANSCRIPT_SNAPSHOT => Ok(serde_json::to_value(TranscriptPage {
                    thread_id: "thr-resync".into(),
                    items: vec![SequencedTranscriptItem {
                        item_seq: 1,
                        item: TranscriptItem::user("u-1", "hi", "10:00"),
                    }],
                    earliest_seq: Some(1),
                    latest_seq: Some(1),
                    total_items: 1,
                    has_more: false,
                    has_newer: false,
                    payload_blobs: Vec::new(),
                })
                .unwrap()),
                METHOD_GET_CAPABILITIES => Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                    host_id: hid,
                    shared_workspace_id: Some("sws-r2".into()),
                    harnesses: vec![HarnessKind::Codex],
                    models_by_harness: BTreeMap::new(),
                    capabilities: PeerCapabilities::all(),
                    features: vec![
                        FEATURE_CONTEXT_PROPOSALS_V1.into(),
                        FEATURE_PINNED_OUTPUTS_V1.into(),
                    ],
                })
                .unwrap()),
                METHOD_LIST_CONTEXT_PROPOSALS => {
                    let gate = prop_gate_srv.lock().unwrap().take();
                    let label = if let Some((hit_tx, rel_rx, lbl)) = gate {
                        let _ = hit_tx.send(());
                        let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        lbl
                    } else {
                        "init-prop".to_string()
                    };
                    Ok(serde_json::to_value(RemoteListContextProposalsResponse {
                        host_id: hid,
                        thread_id: "thr-resync".into(),
                        pending_proposals: vec![make_prop("thr-resync", &label)],
                    })
                    .unwrap())
                }
                METHOD_LIST_PINNED_OUTPUTS => {
                    let gate = pin_gate_srv.lock().unwrap().take();
                    let label = if let Some((hit_tx, rel_rx, lbl)) = gate {
                        let _ = hit_tx.send(());
                        let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        lbl
                    } else {
                        "init-pin".to_string()
                    };
                    Ok(serde_json::to_value(RemotePinnedOutputsResponse {
                        host_id: hid,
                        thread_id: "thr-resync".into(),
                        pinned_outputs: vec![make_pin("thr-resync", &label)],
                    })
                    .unwrap())
                }
                METHOD_RESOLVE_CONTEXT_PROPOSAL => {
                    let pid = params
                        .get("proposal_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("p")
                        .to_string();
                    Ok(serde_json::to_value(RemoteResolveContextProposalResponse {
                        host_id: hid,
                        thread_id: "thr-resync".into(),
                        proposal_id: pid,
                        resolved: true,
                        already_resolved: false,
                        pending_proposals: Vec::new(),
                    })
                    .unwrap())
                }
                METHOD_SET_PINNED_OUTPUT => Ok(serde_json::to_value(RemotePinnedOutputsResponse {
                    host_id: hid,
                    thread_id: "thr-resync".into(),
                    pinned_outputs: vec![make_pin("thr-resync", "fresh-pin-from-mutation")],
                })
                .unwrap()),
                crate::peer::METHOD_UNSUBSCRIBE_THREAD_VIEW => Ok(json!({ "ok": true })),
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *hid_slot.lock().unwrap() = mock.host_id.clone();

    client
        .handle
        .try_send(UiCommand::OpenRemoteThread {
            host_id: mock.host_id.clone(),
            thread_id: "thr-resync".into(),
            shared_workspace_id: Some("sws-r2".into()),
            tail_limit: 40,
            stream_queue_capacity: None,
        })
        .unwrap();
    let view_gen = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadOpened {
            view_generation, ..
        } => Some(view_generation),
        _ => None,
    });
    let mut init_p = false;
    let mut init_k = false;
    let dl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl && (!init_p || !init_k) {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemoteContextProposalsLoaded { .. } => init_p = true,
                CoreEvent::RemotePinnedOutputsLoaded { .. } => init_k = true,
                _ => {}
            }
        }
    }
    assert!(init_p && init_k);

    // Arm slow gates on lagged resync!
    let (p_hit_tx, p_hit_rx) = std::sync::mpsc::channel();
    let (p_rel_tx, p_rel_rx) = std::sync::mpsc::channel();
    *prop_gate.lock().unwrap() = Some((p_hit_tx, p_rel_rx, "stale-resync-prop".into()));
    let (k_hit_tx, k_hit_rx) = std::sync::mpsc::channel();
    let (k_rel_tx, k_rel_rx) = std::sync::mpsc::channel();
    *pin_gate.lock().unwrap() = Some((k_hit_tx, k_rel_rx, "stale-resync-pin".into()));

    // Trigger lagged resync -> wait until `sync_remote_view_stream_extensions` enters list_context_proposals
    // (after having captured its pre-RPC baseline `sync_seq`!).
    let _ = push_tx.send(PeerPushEvent::ThreadViewLagged {
        subscription_id: 11,
        host_id: mock.host_id.clone(),
        thread_id: "thr-resync".into(),
        missed_from_seq: 1,
    });
    p_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // While lagged resync is stalled in flight, perform independent resolve & pin mutations!
    client
        .handle
        .try_send(UiCommand::ResolveRemoteContextProposal {
            operation_id: "op-res-newer".into(),
            host_id: mock.host_id.clone(),
            thread_id: "thr-resync".into(),
            shared_workspace_id: Some("sws-r2".into()),
            proposal_id: "init-prop".into(),
            decision: RemoteContextProposalDecision::Ignore,
            view_generation: Some(view_gen),
            request_seq: 0,
        })
        .unwrap();
    client
        .handle
        .try_send(UiCommand::SetRemotePinnedOutput {
            operation_id: "op-pin-newer".into(),
            host_id: mock.host_id.clone(),
            thread_id: "thr-resync".into(),
            shared_workspace_id: Some("sws-r2".into()),
            action: RemotePinnedOutputAction::Pin {
                item_id: "fresh-pin-from-mutation".into(),
                item_seq: 1,
                preview_text: "fresh".into(),
            },
            view_generation: Some(view_gen),
            request_seq: 0,
        })
        .unwrap();
    let mut got_res = false;
    let mut got_pin = false;
    let dl_mut = Instant::now() + Duration::from_secs(5);
    while Instant::now() < dl_mut && (!got_res || !got_pin) {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::RemoteContextProposalResolved { operation_id, .. }
                    if operation_id == "op-res-newer" =>
                {
                    got_res = true;
                }
                CoreEvent::RemotePinnedOutputsUpdated {
                    operation_id: Some(ref op_id),
                    ..
                } if op_id == "op-pin-newer" => {
                    got_pin = true;
                }
                _ => {}
            }
        }
    }
    assert!(got_res && got_pin);

    // Release stalled lagged resync gates -> stale snapshots MUST be dropped!
    let _ = p_rel_tx.send(());
    k_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let _ = k_rel_tx.send(());

    let quiet_dl = Instant::now() + Duration::from_millis(350);
    while Instant::now() < quiet_dl {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(40)) {
            assert!(
                !matches!(
                    seq.event,
                    CoreEvent::RemoteContextProposalsLoaded { .. }
                        | CoreEvent::RemotePinnedOutputsLoaded { .. }
                ),
                "slow stream extension resync must NOT overwrite newer independent resolve/pin, got: {:?}",
                seq.event
            );
        }
    }
}

#[test]
fn wo211b_r2_p2_04_capabilities_refresh_epoch_drops_stale_workspace_receipt() {
    // 1. Store-level unit check for `capabilities_refresh_epoch`.
    let mut store = WorkbenchStore::empty_state();
    let make_caps = |sw: Option<&str>, model: &str| {
        let mut models = BTreeMap::new();
        models.insert(HarnessKind::Codex, vec![model.to_string()]);
        RemoteCapabilitiesResponse {
            host_id: "host-epoch".into(),
            shared_workspace_id: sw.map(str::to_string),
            harnesses: vec![HarnessKind::Codex],
            models_by_harness: models,
            capabilities: PeerCapabilities::all(),
            features: Vec::new(),
        }
    };
    assert!(store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(Some("sws-1"), "old-ws"),
        Some(0),
    ));
    assert!(store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(None, "fresh-host"),
        Some(1),
    ));
    assert_eq!(store.capabilities_refresh_epoch_for("host-epoch"), 1);
    // Late pre-refresh workspace receipt (epoch 0 < 1) MUST be rejected!
    assert!(!store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(Some("sws-1"), "late-stale-ws"),
        Some(0),
    ));
    assert_eq!(
        store
            .remote_capabilities_for("host-epoch", Some("sws-1"))
            .unwrap()
            .models_by_harness[&HarnessKind::Codex],
        vec!["fresh-host".to_string()]
    );
    // Post-refresh workspace receipt (epoch 1 >= 1) is accepted!
    assert!(store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(Some("sws-1"), "fresh-ws"),
        Some(1),
    ));
    assert_eq!(
        store
            .remote_capabilities_for("host-epoch", Some("sws-1"))
            .unwrap()
            .models_by_harness[&HarnessKind::Codex],
        vec!["fresh-ws".to_string()]
    );

    // 2. End-to-end CoreWorker race: slow workspace load (epoch 0) finishes AFTER host-level
    //    refresh (epoch 1) -> CoreWorker drops the stale workspace receipt!
    let dir = wo211b_temp_dir("r2-p2-04-caps-epoch");
    let hid_slot = Arc::new(Mutex::new(String::new()));
    let hid_srv = Arc::clone(&hid_slot);
    let (ws_hit_tx, ws_hit_rx) = std::sync::mpsc::channel::<()>();
    let (ws_rel_tx, ws_rel_rx) = std::sync::mpsc::channel::<()>();
    let ws_gate = Arc::new(Mutex::new(Some((ws_hit_tx, ws_rel_rx))));
    let ws_gate_srv = Arc::clone(&ws_gate);

    let (client, mock, _push_tx, _conn) =
        spawn_client_and_push_mock_server(&dir, "r2-p2-04", move |method, params| {
            let hid = hid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => {
                    let sw = params
                        .get("shared_workspace_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let refresh = params
                        .get("refresh")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if sw.as_deref() == Some("sws-1") && !refresh {
                        if let Some((hit_tx, rel_rx)) = ws_gate_srv.lock().unwrap().take() {
                            let _ = hit_tx.send(());
                            let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        }
                        let mut m = BTreeMap::new();
                        m.insert(HarnessKind::Codex, vec!["stale-ws-model".into()]);
                        return Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                            host_id: hid,
                            shared_workspace_id: sw,
                            harnesses: vec![HarnessKind::Codex],
                            models_by_harness: m,
                            capabilities: PeerCapabilities::all(),
                            features: Vec::new(),
                        })
                        .unwrap());
                    }
                    let mut m = BTreeMap::new();
                    m.insert(HarnessKind::Codex, vec!["fresh-host-model".into()]);
                    Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                        host_id: hid,
                        shared_workspace_id: sw,
                        harnesses: vec![HarnessKind::Codex],
                        models_by_harness: m,
                        capabilities: PeerCapabilities::all(),
                        features: vec![FEATURE_REMOTE_STEER_V1.into()],
                    })
                    .unwrap())
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *hid_slot.lock().unwrap() = mock.host_id.clone();

    // Start slow workspace capabilities query (epoch 0).
    client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: mock.host_id.clone(),
            shared_workspace_id: Some("sws-1".into()),
            refresh: false,
        })
        .unwrap();
    ws_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // Trigger host-level refresh (advances epoch 0 -> 1).
    client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: mock.host_id.clone(),
            shared_workspace_id: None,
            refresh: true,
        })
        .unwrap();
    let (host_caps, host_epoch) = recv_matching(&client.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteCapabilitiesLoaded {
            capabilities,
            refresh_epoch,
        } if capabilities.host_id == mock.host_id => Some((capabilities, refresh_epoch)),
        _ => None,
    });
    assert_eq!(host_epoch, 1);
    assert_eq!(
        host_caps.models_by_harness[&HarnessKind::Codex],
        vec!["fresh-host-model".to_string()]
    );

    // Release slow pre-refresh workspace query -> MUST be dropped!
    let _ = ws_rel_tx.send(());
    let quiet_dl = Instant::now() + Duration::from_millis(350);
    while Instant::now() < quiet_dl {
        if let Some(seq) = client.handle.recv_event_timeout(Duration::from_millis(40)) {
            assert!(
                !matches!(seq.event, CoreEvent::RemoteCapabilitiesLoaded { .. }),
                "pre-refresh workspace capabilities receipt must be dropped, got: {:?}",
                seq.event
            );
        }
    }

    // 3. Same-epoch out-of-order scenario (R2-P2-04):
    //    host refresh (epoch=1) -> workspace query (epoch=1) returns FIRST ->
    //    host receipt (epoch=1) returns SECOND & clears workspace cache ->
    //    UI automatically re-fetches workspace query (epoch=1) ->
    //    Store MUST keep epoch=1 (NOT overshoot to 2) and accept the workspace receipt!
    let mut ooo_store = WorkbenchStore::empty_state();
    assert!(ooo_store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(Some("sws-ooo"), "ws-first-v1"),
        Some(1),
    ));
    assert_eq!(ooo_store.capabilities_refresh_epoch_for("host-epoch"), 1);
    assert!(ooo_store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(None, "host-second-v1"),
        Some(1),
    ));
    assert_eq!(
        ooo_store.capabilities_refresh_epoch_for("host-epoch"),
        1,
        "same-epoch host receipt MUST NOT overshoot Store epoch from 1 to 2"
    );
    assert_eq!(
        ooo_store
            .remote_capabilities_for("host-epoch", Some("sws-ooo"))
            .unwrap()
            .models_by_harness[&HarnessKind::Codex],
        vec!["host-second-v1".to_string()],
        "host receipt must clear stale workspace cache until UI re-fetches"
    );
    assert!(
        ooo_store.apply_remote_capabilities_loaded_with_epoch(
            make_caps(Some("sws-ooo"), "ws-refetched-v1"),
            Some(1),
        ),
        "UI auto-refetched workspace capabilities at same epoch=1 MUST be accepted"
    );
    assert_eq!(
        ooo_store
            .remote_capabilities_for("host-epoch", Some("sws-ooo"))
            .unwrap()
            .models_by_harness[&HarnessKind::Codex],
        vec!["ws-refetched-v1".to_string()]
    );
    // Older epoch=0 receipt is STILL rejected, and legacy `None` host refresh still bumps epoch.
    assert!(!ooo_store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(Some("sws-ooo"), "ws-stale-v0"),
        Some(0),
    ));
    assert!(ooo_store.apply_remote_capabilities_loaded_with_epoch(
        make_caps(None, "host-legacy-none"),
        None,
    ));
    assert_eq!(ooo_store.capabilities_refresh_epoch_for("host-epoch"), 2);

    // 4. End-to-end CoreWorker + Store same-epoch out-of-order flow (R2-P2-04):
    //    host refresh (epoch=1, gated) -> workspace query (epoch=1) returns FIRST ->
    //    host receipt (epoch=1) returns SECOND & clears workspace cache ->
    //    UI auto-refetches workspace query (epoch=1) -> Store accepts it!
    let dir_ooo = wo211b_temp_dir("r2-p2-04-same-epoch-ooo");
    let ooo_hid_slot = Arc::new(Mutex::new(String::new()));
    let ooo_hid_srv = Arc::clone(&ooo_hid_slot);
    let (host_hit_tx, host_hit_rx) = std::sync::mpsc::channel::<()>();
    let (host_rel_tx, host_rel_rx) = std::sync::mpsc::channel::<()>();
    let host_gate = Arc::new(Mutex::new(Some((host_hit_tx, host_rel_rx))));
    let host_gate_srv = Arc::clone(&host_gate);
    let ws_calls = Arc::new(AtomicUsize::new(0));
    let ws_calls_srv = Arc::clone(&ws_calls);

    let (ooo_client, ooo_mock, _ooo_push_tx, _ooo_conn) =
        spawn_client_and_push_mock_server(&dir_ooo, "r2-p2-04-ooo", move |method, params| {
            let hid = ooo_hid_srv.lock().unwrap().clone();
            match method {
                METHOD_GET_CAPABILITIES => {
                    let sw = params
                        .get("shared_workspace_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let refresh = params
                        .get("refresh")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if sw.is_none() && refresh {
                        if let Some((hit_tx, rel_rx)) = host_gate_srv.lock().unwrap().take() {
                            let _ = hit_tx.send(());
                            let _ = rel_rx.recv_timeout(Duration::from_secs(5));
                        }
                        let mut m = BTreeMap::new();
                        m.insert(HarnessKind::Codex, vec!["host-refreshed-e1".into()]);
                        return Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                            host_id: hid,
                            shared_workspace_id: None,
                            harnesses: vec![HarnessKind::Codex],
                            models_by_harness: m,
                            capabilities: PeerCapabilities::all(),
                            features: vec![FEATURE_REMOTE_STEER_V1.into()],
                        })
                        .unwrap());
                    }
                    let n = ws_calls_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut m = BTreeMap::new();
                    m.insert(HarnessKind::Codex, vec![format!("ws-e1-call-{n}")]);
                    Ok(serde_json::to_value(RemoteCapabilitiesResponse {
                        host_id: hid,
                        shared_workspace_id: sw,
                        harnesses: vec![HarnessKind::Codex],
                        models_by_harness: m,
                        capabilities: PeerCapabilities::all(),
                        features: vec![FEATURE_REMOTE_STEER_V1.into()],
                    })
                    .unwrap())
                }
                other => Err((404, "unknown_method".into(), other.to_string())),
            }
        });
    *ooo_hid_slot.lock().unwrap() = ooo_mock.host_id.clone();

    // Start host-level refresh (bumps CoreWorker epoch 0 -> 1, gated on mock server).
    ooo_client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: ooo_mock.host_id.clone(),
            shared_workspace_id: None,
            refresh: true,
        })
        .unwrap();
    host_hit_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // While host refresh is still in flight, issue workspace query (captures same epoch=1)
    // and observe it returning FIRST!
    ooo_client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: ooo_mock.host_id.clone(),
            shared_workspace_id: Some("sws-ooo".into()),
            refresh: false,
        })
        .unwrap();
    let (ws_first_caps, ws_first_ep) =
        recv_matching(&ooo_client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteCapabilitiesLoaded {
                capabilities,
                refresh_epoch,
            } if capabilities.host_id == ooo_mock.host_id
                && capabilities.shared_workspace_id.as_deref() == Some("sws-ooo") =>
            {
                Some((capabilities, refresh_epoch))
            }
            _ => None,
        });
    assert_eq!(ws_first_ep, 1);

    let mut live_store = WorkbenchStore::empty_state();
    assert!(live_store.apply_remote_capabilities_loaded_with_epoch(
        ws_first_caps,
        Some(ws_first_ep),
    ));
    assert_eq!(live_store.capabilities_refresh_epoch_for(&ooo_mock.host_id), 1);

    // Release host refresh -> arrives SECOND with same epoch=1, clears workspace cache,
    // and MUST keep Store epoch at 1!
    let _ = host_rel_tx.send(());
    let (host_e1_caps, host_e1_ep) =
        recv_matching(&ooo_client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteCapabilitiesLoaded {
                capabilities,
                refresh_epoch,
            } if capabilities.host_id == ooo_mock.host_id
                && capabilities.shared_workspace_id.is_none() =>
            {
                Some((capabilities, refresh_epoch))
            }
            _ => None,
        });
    assert_eq!(host_e1_ep, 1);
    assert!(live_store.apply_remote_capabilities_loaded_with_epoch(
        host_e1_caps,
        Some(host_e1_ep),
    ));
    assert_eq!(
        live_store.capabilities_refresh_epoch_for(&ooo_mock.host_id),
        1
    );

    // Simulate UI auto-refetching workspace capabilities (`refresh: false`) -> CoreWorker emits
    // epoch=1 -> Store MUST accept it instead of falsely dropping it as stale!
    ooo_client
        .handle
        .try_send(UiCommand::LoadRemoteCapabilities {
            host_id: ooo_mock.host_id.clone(),
            shared_workspace_id: Some("sws-ooo".into()),
            refresh: false,
        })
        .unwrap();
    let (ws_refetch_caps, ws_refetch_ep) =
        recv_matching(&ooo_client.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::RemoteCapabilitiesLoaded {
                capabilities,
                refresh_epoch,
            } if capabilities.host_id == ooo_mock.host_id
                && capabilities.shared_workspace_id.as_deref() == Some("sws-ooo") =>
            {
                Some((capabilities, refresh_epoch))
            }
            _ => None,
        });
    assert_eq!(ws_refetch_ep, 1);
    assert!(
        live_store.apply_remote_capabilities_loaded_with_epoch(
            ws_refetch_caps,
            Some(ws_refetch_ep),
        ),
        "auto-refetched workspace receipt at epoch=1 MUST be accepted by Store"
    );
    assert_eq!(
        live_store
            .remote_capabilities_for(&ooo_mock.host_id, Some("sws-ooo"))
            .unwrap()
            .models_by_harness[&HarnessKind::Codex],
        vec!["ws-e1-call-2".to_string()]
    );
}

#[test]
fn wo211b_r2_p1_02_acp_delayed_steer_preserves_require_steer_and_returns_real_receipt() {
    use super::agy::FixedAgyStatus;
    use super::prediction::user_turn;
    use crate::control::control_oneshot;
    use crate::peer::{METHOD_LIST_SHARED_WORKSPACES, PeerContext};

    #[derive(Clone, Copy)]
    enum MockAcpAction {
        /// Hold `s2c_write` open and let the test drive responses manually via channel.
        Manual,
        /// Immediately close `s2c_write` after receiving `session/prompt` (simulated crash/disconnect).
        DisconnectOnPrompt,
    }

    let setup_acp_worker = |with_unfinished_frame: bool,
                            extra_in_flight: Option<i64>,
                            action: MockAcpAction| {
        let (mut worker, thread, user, mut agy, _seed_now) = user_turn(HarnessKind::Agy);
        let tid = thread.id.clone();
        let mut req = worker
            .prediction_request(true, &thread, "原始问题", &user)
            .unwrap();
        req.nonce = "17d4f30ac8ab0123".into();
        agy.prediction = TurnPrediction::new(Some(req));
        let mut in_flight = HashSet::from([999]);
        if let Some(other) = extra_in_flight {
            in_flight.insert(other);
        }
        agy.in_flight_prompt_ids = in_flight;
        worker.active_agy_turns.insert(tid.clone(), agy);
        worker.agy_native_reader = Arc::new(FixedAgyStatus(AgyNativeStatus::Idle));
        worker.agy_factory = Some(Arc::new(|_| {
            panic!("RequireSteer ACP steer must NEVER fall back to Auto / spawn new client")
        }));

        let captured_prompts = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
        let cap_srv = Arc::clone(&captured_prompts);
        let (prompt_seen_tx, prompt_seen_rx) = std::sync::mpsc::channel::<(i64, String)>();
        let (s2c_cmd_tx, s2c_cmd_rx) = std::sync::mpsc::channel::<Option<serde_json::Value>>();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let writer_handle = thread::spawn(move || {
            let mut w = s2c_write;
            while let Ok(Some(val)) = s2c_cmd_rx.recv() {
                let s = serde_json::to_string(&val).unwrap();
                if w.write_all(s.as_bytes()).is_err()
                    || w.write_all(b"\n").is_err()
                    || w.flush().is_err()
                {
                    break;
                }
            }
            drop(w);
        });
        let s2c_cmd_tx_for_reader = s2c_cmd_tx.clone();
        let reader_handle = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim())
                    && msg.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                {
                    let req_id = msg.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let text = msg
                        .pointer("/params/prompt/0/text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    cap_srv.lock().unwrap().push((req_id, text.clone()));
                    let _ = prompt_seen_tx.send((req_id, text));
                    if matches!(action, MockAcpAction::DisconnectOnPrompt) {
                        let _ = s2c_cmd_tx_for_reader.send(None);
                    }
                }
                line.clear();
            }
            let _ = s2c_cmd_tx_for_reader.send(None);
        });
        let client = AgyClient::from_io(s2c_read, c2s_write);
        worker.agy_clients.insert(tid.clone(), client);
        worker.agy_session_ids.insert(tid.clone(), "acp-native-1".into());

        let now = unix_epoch_ms();
        let sws_id = "sws-acp-delayed".to_string();
        let _ = worker
            .db
            .update_thread_config(&tid, Some("gemini-3-pro"), None, now);
        worker
            .db
            .upsert_shared_workspace(&thread.workspace_id, Some(&sws_id), true, now)
            .unwrap();
        let peer_fp = "a".repeat(64);
        worker
            .db
            .upsert_paired_peer(&PairedPeerRecord {
                host_id: "peer-acp-caller".into(),
                display_name: "peer-acp-caller".into(),
                cert_sha256: peer_fp.clone(),
                endpoints: vec!["127.0.0.1:1".into()],
                relay_url: None,
                paired_at_ms: now,
                revoked: false,
                updated_at_ms: now,
            })
            .unwrap();
        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Agy, vec!["gemini-3-pro".to_string()]);
        worker
            .db
            .upsert_peer_grant_with_version(
                "peer-acp-caller",
                0,
                &PeerGrantDraft {
                    allow_all_workspaces: false,
                    allowed_workspace_ids: vec![sws_id.clone()],
                    allowed_harnesses: vec![HarnessKind::Agy],
                    allowed_models,
                    capabilities: PeerCapabilities::all(),
                    expires_at_ms: None,
                },
                now,
            )
            .expect("test peer grant must be persisted");
        let ctx = PeerContext {
            caller_host_id: "peer-acp-caller".into(),
            caller_fp: peer_fp,
            conn_id: 1,
        };

        if with_unfinished_frame {
            // Emit an unclosed prediction frame owned by 999 so the next steer enters `deferred_steers`.
            worker.handle_agy_event(
                tid.clone(),
                AgyEvent::SessionUpdate {
                    session_id: "acp-native-1".into(),
                    update: AgySessionUpdate::AgentText {
                        text: "正文\n⟦SB1:17d4f30ac8ab0123⟧[\"隐藏".into(),
                        message_id: Some("msg-old".into()),
                    },
                },
            );
        }
        (
            worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        )
    };

    let pump_one_agy_event = |worker: &mut CoreWorker, tid: &str| {
        let ev = worker.agy_clients[tid]
            .event_receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("expected AgyEvent from mock ACP transport");
        worker.handle_agy_event(tid.to_string(), ev);
    };

    let make_steer_params = |sws_id: &str, tid: &str, msg: &str| {
        serde_json::to_value(RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.to_string()),
            thread_id: tid.to_string(),
            message: msg.to_string(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .unwrap()
    };

    // Case 1a (R4-P1-01): Deferred ACP RequireSteer suspends reply both while queued AND after
    //         `session/prompt` enqueue, replying `{ ok: true, steered: true }` ONLY once ACP
    //         returns a real JSON-RPC success response for that `request_id`.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-ok"),
            reply_tx,
            now,
        );
        thread::sleep(Duration::from_millis(40));
        if reply_handle.is_finished() {
            panic!(
                "deferred ACP steer MUST NOT reply before real dispatch, got: {:?}",
                reply_handle.join()
            );
        }
        {
            let turn = &worker.active_agy_turns[&tid];
            let (owner, waiting) = turn.deferred_steers.as_ref().unwrap();
            assert_eq!(*owner, 999);
            assert_eq!(waiting.len(), 1);
            assert_eq!(waiting[0].steer_policy, PromptSteerPolicy::RequireSteer);
            assert!(waiting[0].pending_remote_reply.is_some());
        }
        // Prove CoreWorker is non-blocking: another Peer RPC completes immediately!
        let (ws_tx, ws_rx) = control_oneshot();
        worker.handle_peer_rpc_control_call(&ctx, METHOD_LIST_SHARED_WORKSPACES, json!({}), ws_tx, now);
        match ws_rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => assert!(r.ok),
            other => panic!("unexpected list_shared_workspaces response: {other:?}"),
        }

        // Settle owner prompt normally -> deferred RequireSteer writes `session/prompt` to ACP,
        // but MUST STILL wait for real ACP acceptance/response before replying!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        let (req_id, seen_text) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected deferred session/prompt on ACP stdin");
        assert_eq!(seen_text, "acp-delayed-ok");
        assert!(
            worker
                .pending_remote_acp_steer_replies
                .contains_key(&(tid.clone(), req_id)),
            "dispatched ACP RequireSteer must remain correlated by (thread_id, request_id)"
        );
        thread::sleep(Duration::from_millis(40));
        assert!(
            !reply_handle.is_finished(),
            "ACP RequireSteer must NOT reply ok:true merely on writer-queue enqueue"
        );

        // Mock ACP returns real JSON-RPC success response -> NOW remote gets `steered: true`.
        s2c_cmd_tx
            .send(Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "stopReason": "end_turn" }
            })))
            .unwrap();
        pump_one_agy_event(&mut worker, &tid);
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(r.ok, "expected ok steer reply after real JSON-RPC ok, got: {r:?}");
                let body = r.result.as_ref().expect("expected ok steer payload");
                assert_eq!(body.get("ok").and_then(|v| v.as_bool()), Some(true));
                assert_eq!(body.get("steered").and_then(|v| v.as_bool()), Some(true));
            }
            other => panic!("unexpected deferred ACP steer response: {other:?}"),
        }
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
        assert_eq!(captured_prompts.lock().unwrap().len(), 1);
    }

    // Case 1b (R4-P1-01): Explicit sole-in-flight ACP streaming acceptance event settles
    //         `steered: true` without waiting for full turn completion.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            _captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-stream-ack"),
            reply_tx,
            now,
        );
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        let (req_id, seen_text) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected deferred session/prompt on ACP stdin");
        assert_eq!(seen_text, "acp-delayed-stream-ack");
        thread::sleep(Duration::from_millis(40));
        assert!(
            !reply_handle.is_finished(),
            "must still await stream evidence or PromptCompleted"
        );

        // Server emits real ACP `agent_message_chunk` for the active session while `req_id` is
        // the sole in-flight prompt -> settles `ok: true, steered: true` immediately!
        s2c_cmd_tx
            .send(Some(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "acp-native-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "已收到插话，立即调整。" }
                    }
                }
            })))
            .unwrap();
        pump_one_agy_event(&mut worker, &tid);
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(r.ok, "expected ok steer reply on sole stream ack, got: {r:?}");
                let body = r.result.as_ref().expect("expected ok steer payload");
                assert_eq!(body.get("steered").and_then(|v| v.as_bool()), Some(true));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(
            !worker
                .pending_remote_acp_steer_replies
                .contains_key(&(tid.clone(), req_id))
        );
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case 1c (R4-P1-01): Deferred ACP steer receives JSON-RPC error after dispatch ->
    //         remote receives real `409 steer_failed`, NEVER false `steered: true`.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            _captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-rpc-err"),
            reply_tx,
            now,
        );
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        let (req_id, _) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected deferred session/prompt");
        thread::sleep(Duration::from_millis(40));
        assert!(!reply_handle.is_finished());

        s2c_cmd_tx
            .send(Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32001, "message": "acp session rejected steer prompt" }
            })))
            .unwrap();
        pump_one_agy_event(&mut worker, &tid);
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "JSON-RPC error must fail steer, got: {r:?}");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
                assert!(
                    r.error_message
                        .as_deref()
                        .unwrap_or("")
                        .contains("acp session rejected steer prompt"),
                    "unexpected error message: {:?}",
                    r.error_message
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case 1d (R4-P1-01): ACP transport disconnects immediately after `session/prompt` dispatch ->
    //         remote receives real `409 steer_failed` via `TransportClosed` teardown + Drop!
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            _captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::DisconnectOnPrompt);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-disconnect-after-dispatch"),
            reply_tx,
            now,
        );
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        let (req_id, _) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected deferred session/prompt before disconnect");
        assert!(
            worker
                .pending_remote_acp_steer_replies
                .contains_key(&(tid.clone(), req_id))
        );
        // Pump the resulting `TransportClosed` emitted by `AgyClient` reader on EOF.
        pump_one_agy_event(&mut worker, &tid);
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "post-dispatch ACP disconnect must fail steer, got: {r:?}");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        drop(s2c_cmd_tx);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case 1e (R4-P1-01): Direct ACP `RequireSteer` (no deferred frame) while owner 999 is still
    //         in flight MUST NOT falsely confirm on owner's concurrent stream chunks, and MUST
    //         deliver real `409 steer_failed` when ACP returns JSON-RPC error for its `request_id`.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            _captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(false, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-direct-concurrent-err"),
            reply_tx,
            now,
        );
        let (req_id, seen_text) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected direct session/prompt on ACP stdin");
        assert_eq!(seen_text, "acp-direct-concurrent-err");
        assert_eq!(worker.active_agy_turns[&tid].in_flight_prompt_ids.len(), 2);

        // Concurrent stream chunk from owner 999 arrives while both {999, req_id} are in flight ->
        // MUST NOT falsely confirm `req_id` as steered:true!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-1".into(),
                update: AgySessionUpdate::AgentText {
                    text: "owner-999 still streaming".into(),
                    message_id: Some("msg-999".into()),
                },
            },
        );
        thread::sleep(Duration::from_millis(40));
        assert!(
            !reply_handle.is_finished(),
            "concurrent owner stream chunk MUST NOT falsely confirm pending RequireSteer"
        );

        // ACP now rejects `req_id` with JSON-RPC error -> remote gets real `409 steer_failed`,
        // while owner 999 stays active!
        s2c_cmd_tx
            .send(Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32600, "message": "concurrent prompt rejected" }
            })))
            .unwrap();
        pump_one_agy_event(&mut worker, &tid);
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "rejected direct steer must fail, got: {r:?}");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
                assert!(
                    r.error_message
                        .as_deref()
                        .unwrap_or("")
                        .contains("concurrent prompt rejected")
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert_eq!(
            worker.active_agy_turns[&tid].in_flight_prompt_ids,
            HashSet::from([999])
        );
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case 2: ACP client disappears before owner settles -> MUST keep RequireSteer (NEVER degrade
    //         to Auto / call `agy_factory` to start a new turn!) and reply `409 steer_failed`.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            _captured_prompts,
            _prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-client-gone"),
            reply_tx,
            now,
        );
        thread::sleep(Duration::from_millis(40));
        assert!(!reply_handle.is_finished());
        let _ = worker.agy_clients.remove(&tid);
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "missing ACP client must fail steer");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(!worker.active_agy_turns.contains_key(&tid));
        let _ = s2c_cmd_tx.send(None);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case 3: Owner prompt finishes as `cancelled` -> deferred RequireSteer MUST NOT dispatch
    //         a new prompt on the ACP client and MUST reply `409 steer_failed`.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            _prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-owner-cancelled"),
            reply_tx,
            now,
        );
        thread::sleep(Duration::from_millis(40));
        assert!(!reply_handle.is_finished());
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "cancelled".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "cancelled owner turn must fail deferred RequireSteer");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(!worker.active_agy_turns.contains_key(&tid));
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
        assert!(
            captured_prompts.lock().unwrap().is_empty(),
            "deferred RequireSteer must NOT dispatch after owner turn was cancelled"
        );
    }

    // Case 4: ACP client disconnects while deferred RequireSteer is queued -> Drop fail-closed
    //         replies `409 steer_failed` immediately.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            _captured_prompts,
            _prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-disconnect"),
            reply_tx,
            now,
        );
        thread::sleep(Duration::from_millis(40));
        assert!(!reply_handle.is_finished());
        worker.handle_agy_disconnect(
            tid.clone(),
            "simulated acp disconnect".into(),
            Vec::new(),
            now,
        );
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "ACP disconnect must fail deferred RequireSteer");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        let _ = s2c_cmd_tx.send(None);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case 5 (R4-P1-02): Concurrent in-flight requests A (888) and B (999, owner of delayed
    //         RequireSteer C): when B fails OR cancels while A is still in flight, C MUST
    //         immediately receive `409 steer_failed` and MUST NOT be dispatched!
    for (case_label, abort_err, stop_reason) in [
        (
            "owner-B-error-while-A-in-flight",
            Some(HarnessError::new("owner B failed mid-turn")),
            "error",
        ),
        ("owner-B-cancelled-while-A-in-flight", None, "cancelled"),
    ] {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            _prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, Some(888), MockAcpAction::Manual);
        assert_eq!(
            worker.active_agy_turns[&tid].in_flight_prompt_ids,
            HashSet::from([888, 999])
        );
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, case_label),
            reply_tx,
            now,
        );
        thread::sleep(Duration::from_millis(40));
        assert!(!reply_handle.is_finished());
        // Owner B (999) aborts while A (888) remains in flight.
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: stop_reason.into(),
                message_id: None,
                usage: None,
                error: abort_err,
            },
        );
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(
                    !r.ok,
                    "{case_label}: owner abort with A still in flight must fail C, got: {r:?}"
                );
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
            }
            other => panic!("{case_label}: unexpected response: {other:?}"),
        }
        // Request A (888) must remain in flight untouched, and C must NEVER have been dispatched.
        assert_eq!(
            worker.active_agy_turns[&tid].in_flight_prompt_ids,
            HashSet::from([888]),
            "{case_label}: concurrent request A must remain active"
        );
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
        assert!(
            captured_prompts.lock().unwrap().is_empty(),
            "{case_label}: C must NEVER be dispatched when owner B aborted"
        );
    }

    // Case 6 (R4-P1-03a): Remote receiver drops before owner 999 finishes (simulating 15s client
    //         Peer RPC timeout & draft recovery) -> when owner 999 finishes normally, host MUST
    //         skip dispatching the delayed RequireSteer (`prompt_calls == 0`)!
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            _prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker(true, None, MockAcpAction::Manual);
        let (reply_tx, reply_rx) = control_oneshot();
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-delayed-caller-timed-out"),
            reply_tx,
            now,
        );
        {
            let turn = &worker.active_agy_turns[&tid];
            let (_, waiting) = turn.deferred_steers.as_ref().unwrap();
            assert_eq!(waiting.len(), 1);
            assert!(
                !waiting[0]
                    .pending_remote_reply
                    .as_ref()
                    .unwrap()
                    .is_caller_gone()
            );
        }
        // Simulate remote Peer RPC timing out at 15s and dropping the receiver.
        drop(reply_rx);
        assert!(
            worker.active_agy_turns[&tid]
                .deferred_steers
                .as_ref()
                .unwrap()
                .1[0]
                .pending_remote_reply
                .as_ref()
                .unwrap()
                .is_caller_gone()
        );
        // Owner 999 finishes normally -> host MUST drop delayed steer without sending session/prompt!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-1".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        assert!(!worker.active_agy_turns.contains_key(&tid));
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
        assert_eq!(
            captured_prompts.lock().unwrap().len(),
            0,
            "timed-out deferred ACP RequireSteer must be dropped with prompt_calls == 0"
        );
    }
}

#[test]
fn wo211b_r4_p1_03_codex_require_steer_times_out_before_peer_rpc_deadline() {
    let dir = wo211b_temp_dir("r4-p1-03-codex-steer-timeout");
    let captured_ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let cap_clone = Arc::clone(&captured_ops);
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let release_rx_factory = Arc::clone(&release_rx);

    let codex_factory: CodexClientFactory = Arc::new(move || {
        let cap = Arc::clone(&cap_clone);
        let rel_rx = release_rx_factory.lock().unwrap().take();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let writer = Arc::new(Mutex::new(s2c_write));

        let send_json = |w: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
            let s = serde_json::to_string(&val).unwrap();
            let mut guard = w.lock().unwrap();
            let _ = guard.write_all(s.as_bytes());
            let _ = guard.write_all(b"\n");
            let _ = guard.flush();
        };

        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut rel_rx = rel_rx;
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                send_json(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                        "thread/start" | "thread/resume" => {
                            if let Some(id) = id {
                                send_json(
                                    &writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "thread": { "id": "native-r4-p1-03" } }
                                    }),
                                );
                            }
                        }
                        "turn/start" => {
                            cap.lock().unwrap().push("START".into());
                            if let Some(id) = id {
                                send_json(
                                    &writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": { "turn": { "id": "turn-1" } }
                                    }),
                                );
                            }
                        }
                        "turn/steer" => {
                            cap.lock().unwrap().push("STEER".into());
                            // Deliberately stall beyond the 12s Codex RequireSteer timeout (and
                            // beyond the 15s Peer RPC timeout unless released after assertion).
                            if let Some(rx) = rel_rx.take() {
                                let w_slow = Arc::clone(&writer);
                                thread::spawn(move || {
                                    let _ = rx.recv_timeout(Duration::from_secs(20));
                                    if let Some(id) = id {
                                        let s = serde_json::to_string(&json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": { "turnId": "turn-1" }
                                        }))
                                        .unwrap();
                                        let mut guard = w_slow.lock().unwrap();
                                        let _ = guard.write_all(s.as_bytes());
                                        let _ = guard.write_all(b"\n");
                                        let _ = guard.flush();
                                    }
                                });
                            }
                        }
                        _ => {
                            if let Some(id) = id {
                                send_json(&writer, json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                            }
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    });

    let host = spawn_peer_node(&dir, "host-r4-p1-03", Some(codex_factory));
    let client = spawn_peer_node(&dir, "client-r4-p1-03", None);
    mutually_pair(&host, &client);
    let (project_id, sws_id) =
        open_shared_workspace(&host, &dir.join("ws-r4-p1-03"), "sws-r4-p1-03");
    let thread_id = create_host_thread(&host, &project_id, "R4-P1-03 Codex Steer Timeout");
    set_peer_grant(
        &host,
        &client.host_id,
        0,
        false,
        &[&sws_id],
        PeerCapabilities::all(),
    );

    let client_identity =
        HostIdentity::load_or_generate(&dir.join("client-r4-p1-03").join("peer_identity")).unwrap();
    let host_identity =
        HostIdentity::load_or_generate(&dir.join("host-r4-p1-03").join("peer_identity")).unwrap();
    let trust = Arc::new(LivePeerTrustStore::new());
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: host.host_id.clone(),
            display_name: "host-r4-p1-03".into(),
            cert_sha256: host_identity.cert_sha256().to_string(),
        })
        .unwrap();
    let connector = crate::peer::PeerMtlsConnector::new(client_identity, trust);
    let host_endpoint = host.listen_addr.to_string();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Start Turn 1 and wait until active.
    let _ = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "turn 1".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: false,
        })
        .await
        .unwrap()
    });
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id: tid,
            state: ThreadRunState::Running { .. },
            ..
        } if tid == thread_id => Some(()),
        _ => None,
    });

    // Send remote RequireSteer while mock Codex stalls `turn/steer` > 12s ->
    // MUST explicitly return `504 steer_timeout_unconfirmed` strictly BEFORE the 15s Peer RPC
    // timeout (NEVER disguised as confirmed `409 steer_failed`!)
    let started = Instant::now();
    let steer_err = rt.block_on(async {
        let rpc = crate::peer::PeerRpcClient::connect_tcp(&connector, &host.host_id, &host_endpoint)
            .await
            .unwrap();
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: thread_id.clone(),
            message: "slow-codex-steer".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .await
        .unwrap_err()
    });
    let elapsed = started.elapsed();
    let _ = release_tx.send(());

    assert_eq!(
        steer_err.status_code, 504,
        "dispatched slow Codex RequireSteer must settle with 504 steer_timeout_unconfirmed before 15s Peer RPC timeout, got: {steer_err:?} (elapsed={elapsed:?})"
    );
    assert_eq!(steer_err.code, "steer_timeout_unconfirmed");
    assert!(
        steer_err.message.contains("timed out") && steer_err.message.contains("可能已受理"),
        "expected unconfirmed timeout detail in steer_timeout_unconfirmed reason, got: {}",
        steer_err.message
    );
    assert!(
        is_unconfirmed_remote_prompt_timeout_error(&steer_err, true),
        "client core must classify 504 steer_timeout_unconfirmed as unconfirmed timeout"
    );
    assert!(
        elapsed >= Duration::from_secs(11) && elapsed < crate::peer::DEFAULT_RPC_CALL_TIMEOUT,
        "Codex RequireSteer timeout should trigger around 12s and strictly before 15s Peer RPC timeout, got {elapsed:?}"
    );
    assert_eq!(
        *captured_ops.lock().unwrap(),
        vec!["START".to_string(), "STEER".to_string()],
        "timed-out RequireSteer must NEVER fall back to launching a second turn/start"
    );

    client.handle.shutdown();
    host.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211b_r5_p1_01_acp_old_tool_update_and_historical_events_never_confirm_new_steer() {
    use super::agy::FixedAgyStatus;
    use super::prediction::user_turn;
    use crate::control::control_oneshot;
    use crate::harness::agy::{AgyClient, AgyEvent, AgySessionUpdate, AgyToolCallUpdate};
    use crate::harness::agy_background::{AgyNativeStatus, TrackedBackgroundTask};
    use crate::model::{AgyPlanEntry, AgyPlanStepStatus};
    use crate::peer::{METHOD_THREAD_SEND, PeerContext, PeerGrantDraft};

    let setup_acp_worker = || {
        let (mut worker, thread, user, mut agy, _seed_now) = user_turn(HarnessKind::Agy);
        let tid = thread.id.clone();
        let mut req = worker
            .prediction_request(true, &thread, "原始问题", &user)
            .unwrap();
        req.nonce = "17d4f30ac8ab0123".into();
        agy.prediction = TurnPrediction::new(Some(req));
        agy.in_flight_prompt_ids = HashSet::from([999]);
        worker.active_agy_turns.insert(tid.clone(), agy);
        worker.agy_native_reader = Arc::new(FixedAgyStatus(AgyNativeStatus::Idle));
        worker.agy_factory = Some(Arc::new(|_| {
            panic!("RequireSteer ACP steer must NEVER fall back to Auto / spawn new client")
        }));

        let (prompt_seen_tx, prompt_seen_rx) = std::sync::mpsc::channel::<(i64, String)>();
        let (s2c_cmd_tx, s2c_cmd_rx) = std::sync::mpsc::channel::<Option<serde_json::Value>>();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let writer_handle = thread::spawn(move || {
            let mut w = s2c_write;
            while let Ok(Some(val)) = s2c_cmd_rx.recv() {
                let s = serde_json::to_string(&val).unwrap();
                if w.write_all(s.as_bytes()).is_err()
                    || w.write_all(b"\n").is_err()
                    || w.flush().is_err()
                {
                    break;
                }
            }
            drop(w);
        });
        let s2c_cmd_tx_for_reader = s2c_cmd_tx.clone();
        let reader_handle = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim())
                    && msg.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                {
                    let req_id = msg.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let text = msg
                        .pointer("/params/prompt/0/text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let _ = prompt_seen_tx.send((req_id, text));
                }
                line.clear();
            }
            let _ = s2c_cmd_tx_for_reader.send(None);
        });
        let client = AgyClient::from_io(s2c_read, c2s_write);
        worker.agy_clients.insert(tid.clone(), client);
        worker.agy_session_ids.insert(tid.clone(), "acp-native-r5".into());

        let now = unix_epoch_ms();
        let sws_id = "sws-acp-r5-p101".to_string();
        let _ = worker
            .db
            .update_thread_config(&tid, Some("gemini-3-pro"), None, now);
        worker
            .db
            .upsert_shared_workspace(&thread.workspace_id, Some(&sws_id), true, now)
            .unwrap();
        let peer_fp = "b".repeat(64);
        worker
            .db
            .upsert_paired_peer(&PairedPeerRecord {
                host_id: "peer-acp-r5".into(),
                display_name: "peer-acp-r5".into(),
                cert_sha256: peer_fp.clone(),
                endpoints: vec!["127.0.0.1:1".into()],
                relay_url: None,
                paired_at_ms: now,
                revoked: false,
                updated_at_ms: now,
            })
            .unwrap();
        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Agy, vec!["gemini-3-pro".to_string()]);
        worker
            .db
            .upsert_peer_grant_with_version(
                "peer-acp-r5",
                0,
                &PeerGrantDraft {
                    allow_all_workspaces: false,
                    allowed_workspace_ids: vec![sws_id.clone()],
                    allowed_harnesses: vec![HarnessKind::Agy],
                    allowed_models,
                    capabilities: PeerCapabilities::all(),
                    expires_at_ms: None,
                },
                now,
            )
            .expect("test peer grant persisted");
        let ctx = PeerContext {
            caller_host_id: "peer-acp-r5".into(),
            caller_fp: peer_fp,
            conn_id: 1,
        };
        (
            worker,
            tid,
            sws_id,
            ctx,
            now,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        )
    };

    let make_steer_params = |sws_id: &str, tid: &str, msg: &str| {
        serde_json::to_value(RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.to_string()),
            thread_id: tid.to_string(),
            message: msg.to_string(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .unwrap()
    };

    let make_tool_update = |wire_id: &str, name: &str, status: &str| AgyToolCallUpdate {
        tool_call_id: wire_id.to_string(),
        name: Some(name.to_string()),
        title: Some(name.to_string()),
        kind: Some("execute".to_string()),
        status: Some(status.to_string()),
        args: None,
        raw_output: None,
        content: Vec::new(),
        locations: Vec::new(),
    };

    // Case A (R5-P1-01): Request A starts tool `old`, completes tool `old-done`, owns plan
    // `plan-old` and background wire `bg-old` -> steer B dispatches -> A completes so B becomes
    // the sole in-flight prompt -> old `tool_call_update(old, completed)`, replayed historical
    // `tool_call`s, plan updates, and terminal tool events MUST NOT falsely confirm B -> ACP then
    // returns JSON-RPC error for B -> remote receives real `409 steer_failed`!
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker();

        // Request A (999) starts running tool `old`, completes `old-done`, and creates plan `plan-old`.
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::ToolCall(make_tool_update("old", "run_command", "in_progress")),
            },
        );
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::ToolCall(make_tool_update("old-done", "read_file", "completed")),
            },
        );
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::ToolCall(make_tool_update(
                    "plan-old",
                    "update_steps",
                    "in_progress",
                )),
            },
        );
        worker
            .agy_background_trackers
            .entry(tid.clone())
            .or_default()
            .track_wire_task(
                "bg-old",
                TrackedBackgroundTask {
                    task_id: "acp-native-r5/task-1".into(),
                    task_number: "1".into(),
                    tool_item_id: "item-bg-1".into(),
                    tool_name: "run_command".into(),
                    summary: "bg build".into(),
                    command: Some("cargo build".into()),
                    cwd: None,
                    is_command: true,
                    timer_duration: None,
                    spawned_at: Instant::now(),
                    log_offset: 0,
                    accumulated_output: String::new(),
                    started_at: Instant::now(),
                },
            );

        // Steer B is dispatched concurrently while A (999) is running.
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "steer-B-must-not-false-confirm"),
            reply_tx,
            now,
        );
        let (req_b, _) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected steer B session/prompt");
        assert_eq!(
            worker.active_agy_turns[&tid].in_flight_prompt_ids,
            HashSet::from([999, req_b])
        );

        // Request A (999) completes normally -> steer B is now the sole in-flight prompt!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-r5".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        assert_eq!(
            worker.active_agy_turns[&tid].in_flight_prompt_ids,
            HashSet::from([req_b])
        );

        // 1) Request A's stale `tool_call_update(toolCallId=old, status=completed)` arrives!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::ToolUpdate(make_tool_update(
                    "old",
                    "run_command",
                    "completed",
                )),
            },
        );
        // 2) Unknown wire `tool_call_update` arrives!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::ToolUpdate(make_tool_update(
                    "unseen-update-only",
                    "run_command",
                    "in_progress",
                )),
            },
        );
        // 3) Replayed historical `tool_call` on `old`, `old-done`, `bg-old`, `plan-old`,
        //    plus a plan tool call (`update_steps`) and a terminal tool event!
        for (label, hist_update) in [
            ("old", make_tool_update("old", "run_command", "in_progress")),
            ("old-done", make_tool_update("old-done", "read_file", "in_progress")),
            ("bg-old", make_tool_update("bg-old", "run_command", "in_progress")),
            ("plan-old", make_tool_update("plan-old", "update_steps", "in_progress")),
            ("fresh-plan-call", make_tool_update("fresh-plan-call", "update_steps", "in_progress")),
            ("bg-terminal-frame", make_tool_update("bg-terminal-frame", "run_command", "completed")),
        ] {
            worker.handle_agy_event(
                tid.clone(),
                AgyEvent::SessionUpdate {
                    session_id: "acp-native-r5".into(),
                    update: AgySessionUpdate::ToolCall(hist_update),
                },
            );
            assert!(
                worker
                    .pending_remote_acp_steer_replies
                    .contains_key(&(tid.clone(), req_b)),
                "historical/plan/terminal ToolCall '{label}' must NOT prematurely confirm steer B"
            );
        }
        // 4) Plan update arrives!
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::Plan {
                    entries: vec![AgyPlanEntry {
                        content: "historical step".into(),
                        status: AgyPlanStepStatus::Completed,
                        priority: None,
                    }],
                },
            },
        );

        thread::sleep(Duration::from_millis(40));
        assert!(
            !reply_handle.is_finished(),
            "old ToolUpdate / historical ToolCall / Plan / terminal tool events MUST NOT prematurely confirm steer B"
        );
        assert!(
            worker
                .pending_remote_acp_steer_replies
                .contains_key(&(tid.clone(), req_b)),
            "steer B must still await real acceptance or rejection"
        );

        // Now ACP rejects steer B with JSON-RPC error -> remote receives real `409 steer_failed`!
        s2c_cmd_tx
            .send(Some(json!({
                "jsonrpc": "2.0",
                "id": req_b,
                "error": { "code": -32001, "message": "steer B rejected by acp" }
            })))
            .unwrap();
        let ev = worker.agy_clients[&tid]
            .event_receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("expected PromptCompleted error for steer B");
        worker.handle_agy_event(tid.clone(), ev);

        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok, "rejected steer B must fail, got: {r:?}");
                assert_eq!(r.status_code, 409);
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
                assert!(
                    r.error_message
                        .as_deref()
                        .unwrap_or("")
                        .contains("steer B rejected by acp"),
                    "unexpected error message: {:?}",
                    r.error_message
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }

    // Case B (R5-P1-01 positive check): A strictly fresh, unseen, running, non-plan `ToolCall`
    // while B is the sole in-flight prompt DOES confirm steer B as `ok: true, steered: true`.
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp_worker();
        let (reply_tx, reply_rx) = control_oneshot();
        let reply_handle = thread::spawn(move || reply_rx.recv_timeout(Duration::from_secs(2)));
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "steer-B-fresh-tool-ack"),
            reply_tx,
            now,
        );
        let (req_b, _) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected steer B session/prompt");
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::PromptCompleted {
                request_id: 999,
                session_id: "acp-native-r5".into(),
                stop_reason: "end_turn".into(),
                message_id: None,
                usage: None,
                error: None,
            },
        );
        worker.handle_agy_event(
            tid.clone(),
            AgyEvent::SessionUpdate {
                session_id: "acp-native-r5".into(),
                update: AgySessionUpdate::ToolCall(make_tool_update(
                    "brand-new-b-tool",
                    "read_file",
                    "in_progress",
                )),
            },
        );
        match reply_handle.join().unwrap().unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(r.ok, "fresh unseen running ToolCall for sole steer B must confirm: {r:?}");
                assert_eq!(
                    r.result.as_ref().and_then(|v| v.get("steered")).and_then(|v| v.as_bool()),
                    Some(true)
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(
            !worker
                .pending_remote_acp_steer_replies
                .contains_key(&(tid.clone(), req_b))
        );
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
    }
}

#[test]
fn wo211b_r5_p1_03_acp_dispatched_timeout_returns_504_vs_undispatched_409() {
    use super::agy::FixedAgyStatus;
    use super::prediction::user_turn;
    use crate::control::control_oneshot;
    use crate::harness::agy::{AgyClient, AgyEvent, AgySessionUpdate};
    use crate::harness::agy_background::AgyNativeStatus;
    use crate::peer::{METHOD_THREAD_SEND, PeerContext, PeerGrantDraft};

    assert_eq!(REMOTE_REQUIRE_STEER_TIMEOUT, Duration::from_secs(12));

    let setup_acp = |with_unfinished_frame: bool| {
        let (mut worker, thread, user, mut agy, _seed_now) = user_turn(HarnessKind::Agy);
        let tid = thread.id.clone();
        let mut req = worker
            .prediction_request(true, &thread, "原始问题", &user)
            .unwrap();
        req.nonce = "17d4f30ac8ab0123".into();
        agy.prediction = TurnPrediction::new(Some(req));
        agy.in_flight_prompt_ids = HashSet::from([999]);
        worker.active_agy_turns.insert(tid.clone(), agy);
        worker.agy_native_reader = Arc::new(FixedAgyStatus(AgyNativeStatus::Idle));
        worker.agy_factory = Some(Arc::new(|_| {
            panic!("RequireSteer must never spawn a new ACP client")
        }));

        let captured_prompts = Arc::new(Mutex::new(Vec::<(i64, String)>::new()));
        let cap_srv = Arc::clone(&captured_prompts);
        let (prompt_seen_tx, prompt_seen_rx) = std::sync::mpsc::channel::<(i64, String)>();
        let (s2c_cmd_tx, s2c_cmd_rx) = std::sync::mpsc::channel::<Option<serde_json::Value>>();
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        let writer_handle = thread::spawn(move || {
            let mut w = s2c_write;
            while let Ok(Some(val)) = s2c_cmd_rx.recv() {
                let s = serde_json::to_string(&val).unwrap();
                if w.write_all(s.as_bytes()).is_err()
                    || w.write_all(b"\n").is_err()
                    || w.flush().is_err()
                {
                    break;
                }
            }
            drop(w);
        });
        let s2c_cmd_tx_for_reader = s2c_cmd_tx.clone();
        let reader_handle = thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim())
                    && msg.get("method").and_then(|v| v.as_str()) == Some("session/prompt")
                {
                    let req_id = msg.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                    let text = msg
                        .pointer("/params/prompt/0/text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    cap_srv.lock().unwrap().push((req_id, text.clone()));
                    let _ = prompt_seen_tx.send((req_id, text));
                }
                line.clear();
            }
            let _ = s2c_cmd_tx_for_reader.send(None);
        });
        let client = AgyClient::from_io(s2c_read, c2s_write);
        worker.agy_clients.insert(tid.clone(), client);
        worker.agy_session_ids.insert(tid.clone(), "acp-native-p103".into());

        let now = unix_epoch_ms();
        let sws_id = "sws-acp-r5-p103".to_string();
        let _ = worker
            .db
            .update_thread_config(&tid, Some("gemini-3-pro"), None, now);
        worker
            .db
            .upsert_shared_workspace(&thread.workspace_id, Some(&sws_id), true, now)
            .unwrap();
        let peer_fp = "c".repeat(64);
        worker
            .db
            .upsert_paired_peer(&PairedPeerRecord {
                host_id: "peer-acp-p103".into(),
                display_name: "peer-acp-p103".into(),
                cert_sha256: peer_fp.clone(),
                endpoints: vec!["127.0.0.1:1".into()],
                relay_url: None,
                paired_at_ms: now,
                revoked: false,
                updated_at_ms: now,
            })
            .unwrap();
        let mut allowed_models = BTreeMap::new();
        allowed_models.insert(HarnessKind::Agy, vec!["gemini-3-pro".to_string()]);
        worker
            .db
            .upsert_peer_grant_with_version(
                "peer-acp-p103",
                0,
                &PeerGrantDraft {
                    allow_all_workspaces: false,
                    allowed_workspace_ids: vec![sws_id.clone()],
                    allowed_harnesses: vec![HarnessKind::Agy],
                    allowed_models,
                    capabilities: PeerCapabilities::all(),
                    expires_at_ms: None,
                },
                now,
            )
            .expect("grant persisted");
        let ctx = PeerContext {
            caller_host_id: "peer-acp-p103".into(),
            caller_fp: peer_fp,
            conn_id: 1,
        };
        if with_unfinished_frame {
            worker.handle_agy_event(
                tid.clone(),
                AgyEvent::SessionUpdate {
                    session_id: "acp-native-p103".into(),
                    update: AgySessionUpdate::AgentText {
                        text: "正文\n⟦SB1:17d4f30ac8ab0123⟧[\"隐藏".into(),
                        message_id: Some("msg-old".into()),
                    },
                },
            );
        }
        (
            worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        )
    };

    let make_steer_params = |sws_id: &str, tid: &str, msg: &str| {
        serde_json::to_value(RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.to_string()),
            thread_id: tid.to_string(),
            message: msg.to_string(),
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            steer: true,
        })
        .unwrap()
    };

    // Case 1: Undispatched deferred ACP RequireSteer expires in `deferred_steers` ->
    //         confirmed `409 steer_failed` and NEVER dispatched to ACP (`prompt_calls == 0`)!
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            _prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp(true);
        let (reply_tx, reply_rx) = control_oneshot();
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-undispatched-timeout"),
            reply_tx,
            now,
        );
        {
            let turn = worker.active_agy_turns.get_mut(&tid).unwrap();
            let (_, waiting) = turn.deferred_steers.as_mut().unwrap();
            waiting[0]
                .pending_remote_reply
                .as_mut()
                .unwrap()
                .expire_for_test();
        }
        worker.prune_expired_remote_acp_steer_replies();
        match reply_rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok);
                assert_eq!(
                    r.status_code, 409,
                    "undispatched expired ACP deferred steer must return 409 steer_failed, got: {r:?}"
                );
                assert_eq!(r.error_code.as_deref(), Some("steer_failed"));
                assert!(r.error_message.as_deref().unwrap_or("").contains("未派发"));
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(worker.active_agy_turns[&tid].deferred_steers.is_none());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
        assert!(
            captured_prompts.lock().unwrap().is_empty(),
            "expired undispatched deferred steer must never be sent to ACP"
        );
    }

    // Case 2: Already-dispatched ACP RequireSteer registered in `pending_remote_acp_steer_replies`
    //         expires at 12s without acceptance or rejection -> MUST return
    //         `504 steer_timeout_unconfirmed` (NEVER disguised as confirmed `409 steer_failed`!)
    {
        let (
            mut worker,
            tid,
            sws_id,
            ctx,
            now,
            captured_prompts,
            prompt_seen_rx,
            s2c_cmd_tx,
            reader_handle,
            writer_handle,
        ) = setup_acp(false);
        let (reply_tx, reply_rx) = control_oneshot();
        worker.handle_peer_rpc_control_call(
            &ctx,
            METHOD_THREAD_SEND,
            make_steer_params(&sws_id, &tid, "acp-dispatched-unconfirmed-timeout"),
            reply_tx,
            now,
        );
        let (req_id, seen_text) = prompt_seen_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected dispatched session/prompt");
        assert_eq!(seen_text, "acp-dispatched-unconfirmed-timeout");
        worker
            .pending_remote_acp_steer_replies
            .get_mut(&(tid.clone(), req_id))
            .expect("dispatched ACP steer registered in pending map")
            .expire_for_test();
        worker.prune_expired_remote_acp_steer_replies();
        match reply_rx.recv_timeout(Duration::from_secs(1)).unwrap().unwrap() {
            ControlResponse::PeerRpcResult(r) => {
                assert!(!r.ok);
                assert_eq!(
                    r.status_code, 504,
                    "dispatched ACP steer timeout must return 504 steer_timeout_unconfirmed, got: {r:?}"
                );
                assert_eq!(r.error_code.as_deref(), Some("steer_timeout_unconfirmed"));
                assert!(
                    r.error_message
                        .as_deref()
                        .unwrap_or("")
                        .contains("可能已受理"),
                    "expected unconfirmed warning in 504 message, got: {:?}",
                    r.error_message
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
        assert!(worker.pending_remote_acp_steer_replies.is_empty());
        let _ = s2c_cmd_tx.send(None);
        let _ = worker.agy_clients.remove(&tid);
        let _ = reader_handle.join();
        let _ = writer_handle.join();
        assert_eq!(captured_prompts.lock().unwrap().len(), 1);
    }

    // Case 3: Pure classification invariants for Codex timeout vs rejection and Client RPC mapping.
    assert!(is_codex_steer_timeout_unconfirmed_error(&HarnessError::new(
        "JSON-RPC request 'turn/steer' (id=7) timed out after 12000ms"
    )));
    assert!(!is_codex_steer_timeout_unconfirmed_error(&HarnessError::new(
        "failed to enqueue rpc request 'turn/steer': timed out"
    )));
    assert!(!is_codex_steer_timeout_unconfirmed_error(&HarnessError::rpc(
        -32000,
        "activeTurnNotSteerable timed out"
    )));

    assert!(is_unconfirmed_remote_prompt_timeout_error(
        &PeerRpcError::new(504, "steer_timeout_unconfirmed", "already dispatched"),
        true
    ));
    assert!(is_unconfirmed_remote_prompt_timeout_error(
        &PeerRpcError::new(504, "rpc_timeout", "peer RPC 'thread_send' timed out"),
        true
    ));
    assert!(
        !is_unconfirmed_remote_prompt_timeout_error(
            &PeerRpcError::new(504, "rpc_timeout", "get_capabilities timed out"),
            false
        ),
        "pre-send get_capabilities/upload timeout must remain confirmed non-dispatched failure"
    );
    assert!(!is_unconfirmed_remote_prompt_timeout_error(
        &PeerRpcError::new(409, "steer_failed", "no active turn"),
        true
    ));
    assert!(!is_unconfirmed_remote_prompt_timeout_error(
        &PeerRpcError::new(403, "permission_denied", "allow_steer disabled"),
        false
    ));
    assert!(!is_unconfirmed_remote_prompt_timeout_error(
        &PeerRpcError::new(501, "remote_steer_unsupported", "legacy host"),
        false
    ));
}

#[test]
fn wo211b_r2_p2_05_select_thread_error_carries_target_thread_id() {
    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_in_memory(cfg);

    handle
        .try_send(UiCommand::SelectThread {
            thread_id: "missing-thr-A".into(),
            tail_limit: 40,
        })
        .unwrap();
    let op_a = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, .. } if operation.starts_with("SelectThread") => {
            Some(operation)
        }
        _ => None,
    });
    assert_eq!(op_a, "SelectThread(missing-thr-A)");

    handle
        .try_send(UiCommand::SelectThreadAtSeq {
            thread_id: "missing-thr-B".into(),
            target_seq: 12,
            tail_limit: 40,
        })
        .unwrap();
    let op_b = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, .. } if operation.starts_with("SelectThreadAtSeq") => {
            Some(operation)
        }
        _ => None,
    });
    assert_eq!(op_b, "SelectThreadAtSeq(missing-thr-B)");
}
