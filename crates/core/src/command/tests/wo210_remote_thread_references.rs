use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::super::remote_views::{
    build_legacy_create_thread_params_with_inlined_references,
    build_legacy_thread_send_params_with_inlined_references,
    is_legacy_unknown_references_field_error, normalize_references_for_remote_host,
};
use super::super::*;
use crate::model::{DraftAnnotation, HarnessKind, ThinkingLevel, ThreadReference, TranscriptItem};
use crate::peer::{
    FEATURE_THREAD_REFERENCES_V1, HostIdentity, LivePeerTrustStore, PeerCapabilities,
    PeerGrantDraft, PeerMtlsConnector, PeerRpcClient, PeerRpcError, RemoteCreateThreadParams,
    RemoteGetCapabilitiesParams, RemoteThreadSendParams, ThreadTranscriptSnapshotParams,
    TrustedPeer,
};
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO210_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo210_temp_dir(tag: &str) -> PathBuf {
    let seq = WO210_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo210-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo210 temp dir");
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

struct Wo210PeerNode {
    handle: CoreHandle,
    host_id: String,
    listen_addr: SocketAddr,
    identity_dir: PathBuf,
    db_path: PathBuf,
}

fn spawn_peer_node(
    dir: &Path,
    name: &str,
    codex_factory: Option<CodexClientFactory>,
) -> Wo210PeerNode {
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
    Wo210PeerNode {
        handle,
        host_id,
        listen_addr,
        identity_dir,
        db_path,
    }
}

fn make_capturing_codex_factory(captured_prompts: Arc<Mutex<Vec<String>>>) -> CodexClientFactory {
    let turn_seq = Arc::new(AtomicU64::new(1));
    Arc::new(move || {
        let captured = Arc::clone(&captured_prompts);
        let turns = Arc::clone(&turn_seq);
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
            loop {
                line.clear();
                if br.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let msg: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "id": id.unwrap(),
                            "result": {
                                "userAgent": "mock-codex/wo210",
                                "codexHome": "C:\\codex",
                                "platformFamily": "windows",
                                "platformOs": "windows"
                            }
                        }),
                    ),
                    "model/list" => send(
                        &mut w,
                        json!({
                            "id": id.unwrap(),
                            "result": {
                                "data": [
                                    {
                                        "id": "gpt-5.4",
                                        "model": "gpt-5.4",
                                        "displayName": "GPT-5.4",
                                        "description": "Mock model",
                                        "defaultReasoningEffort": "high",
                                        "supportedReasoningEfforts": ["low", "medium", "high"],
                                        "isDefault": true,
                                        "hidden": false
                                    }
                                ],
                                "nextCursor": null
                            }
                        }),
                    ),
                    "thread/start" => {
                        let seq = turns.fetch_add(1, Ordering::SeqCst);
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": format!("codex-wo210-thr-{seq}") },
                                    "model": msg["params"]["model"].as_str().unwrap_or("gpt-5.4"),
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    "thread/resume" => {
                        let tid = msg["params"]["threadId"]
                            .as_str()
                            .unwrap_or("codex-wo210-thr-resumed")
                            .to_string();
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": {
                                    "thread": { "id": tid },
                                    "model": msg["params"]["model"].as_str().unwrap_or("gpt-5.4"),
                                    "cwd": msg["params"]["cwd"]
                                }
                            }),
                        );
                    }
                    "turn/start" => {
                        let prompt_text = msg["params"]["input"]
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|item| item["text"].as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        captured.lock().unwrap().push(prompt_text);
                        let native_tid = msg["params"]["threadId"]
                            .as_str()
                            .unwrap_or("codex-wo210-thr-1")
                            .to_string();
                        let seq = turns.fetch_add(1, Ordering::SeqCst);
                        let turn_id = format!("turn-wo210-{seq}");
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": {
                                    "turn": { "id": turn_id, "status": "inProgress", "items": [] }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": native_tid,
                                    "turn": { "id": turn_id, "status": "completed", "items": [], "durationMs": 50 }
                                }
                            }),
                        );
                    }
                    _ => {}
                }
            }
        });
        Ok(CodexClient::from_io(s2c_read, c2s_write, None))
    })
}

fn mutually_pair(a: &Wo210PeerNode, b: &Wo210PeerNode) {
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
    host: &Wo210PeerNode,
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

fn open_shared_workspace(host: &Wo210PeerNode, ws_dir: &Path, sws_id: &str) -> (String, String) {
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

async fn connect_rpc_client(client_node: &Wo210PeerNode, server_node: &Wo210PeerNode) -> PeerRpcClient {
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

fn wait_for_captured_prompts(
    captured: &Arc<Mutex<Vec<String>>>,
    expected_len: usize,
    timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        {
            let guard = captured.lock().unwrap();
            if guard.len() >= expected_len {
                return guard.clone();
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let current = captured.lock().unwrap().clone();
    panic!(
        "timed out waiting for {expected_len} captured prompts; got {} ({current:?})",
        current.len()
    );
}

#[test]
fn wo210_remote_params_serde_roundtrip_and_empty_omitted_on_wire() {
    let local_ref = ThreadReference::local("thr-local-1", "本地需求讨论", HarnessKind::Codex);
    let remote_pinned_ref = ThreadReference::remote_pinned(
        "wb-host-a",
        "thr-remote-9",
        "远端架构评审",
        HarnessKind::Agy,
        42,
    );

    // 1. RemoteCreateThreadParams with references roundtrips cleanly and serializes "references".
    let create_with_refs = RemoteCreateThreadParams {
        shared_workspace_id: "sws-wo210".into(),
        harness: HarnessKind::Codex,
        model_id: Some("gpt-5.4".into()),
        thinking_level: Some(ThinkingLevel::High),
        first_prompt: "请结合引用会话分析".into(),
        client_op_id: Some("op-wo210-1".into()),
        references: vec![local_ref.clone(), remote_pinned_ref.clone()],
        annotations: Vec::new(),
        creation_intent: Some("interactive".into()),
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
        permission_mode: None,
    };
    let create_json = serde_json::to_string(&create_with_refs).expect("serialize create params");
    assert!(create_json.contains("\"references\""));
    let create_decoded: RemoteCreateThreadParams =
        serde_json::from_str(&create_json).expect("deserialize create params");
    assert_eq!(create_decoded, create_with_refs);
    assert_eq!(create_decoded.references.len(), 2);
    assert_eq!(create_decoded.references[1].pinned_item_seq, Some(42));

    // 2. RemoteCreateThreadParams with empty references omits "references" on wire.
    let create_plain = RemoteCreateThreadParams {
        shared_workspace_id: "sws-wo210".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        first_prompt: "无引用新建会话".into(),
        client_op_id: None,
        references: Vec::new(),
        annotations: Vec::new(),
        creation_intent: None,
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
        permission_mode: None,
    };
    let create_plain_json =
        serde_json::to_string(&create_plain).expect("serialize plain create params");
    assert!(
        !create_plain_json.contains("\"references\""),
        "empty references must be omitted on wire for legacy deny_unknown_fields hosts"
    );
    let legacy_create_decoded: RemoteCreateThreadParams = serde_json::from_str(
        r#"{"shared_workspace_id":"sws-wo210","harness":"Codex","first_prompt":"legacy"}"#,
    )
    .expect("legacy create payload without references must deserialize");
    assert!(legacy_create_decoded.references.is_empty());

    // 3. RemoteThreadSendParams with references roundtrips cleanly and serializes "references".
    let send_with_refs = RemoteThreadSendParams {
        shared_workspace_id: Some("sws-wo210".into()),
        thread_id: "thr-target-1".into(),
        message: "继续排查".into(),
        references: vec![local_ref, remote_pinned_ref],
        annotations: Vec::new(),
        steer: false,
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
    };
    let send_json = serde_json::to_string(&send_with_refs).expect("serialize send params");
    assert!(send_json.contains("\"references\""));
    let send_decoded: RemoteThreadSendParams =
        serde_json::from_str(&send_json).expect("deserialize send params");
    assert_eq!(send_decoded, send_with_refs);

    // 4. RemoteThreadSendParams with empty references omits "references" on wire.
    let send_plain = RemoteThreadSendParams {
        shared_workspace_id: None,
        thread_id: "thr-target-1".into(),
        message: "普通追问".into(),
        references: Vec::new(),
        annotations: Vec::new(),
        steer: false,
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
    };
    let send_plain_json = serde_json::to_string(&send_plain).expect("serialize plain send params");
    assert!(
        !send_plain_json.contains("\"references\""),
        "empty references must be omitted on wire for legacy deny_unknown_fields hosts"
    );
    let legacy_send_decoded: RemoteThreadSendParams =
        serde_json::from_str(r#"{"thread_id":"thr-target-1","message":"legacy"}"#)
            .expect("legacy send payload without references must deserialize");
    assert!(legacy_send_decoded.references.is_empty());
}

#[test]
fn wo210_normalize_references_and_legacy_fallback_payload_formatting() {
    let caller_local_pinned =
        ThreadReference::local_pinned("thr-a1", "本机定位日志", HarnessKind::Codex, 17);
    let target_host_pinned = ThreadReference::remote_pinned(
        "wb-host-b",
        "thr-b2",
        "对端主机历史会话",
        HarnessKind::Agy,
        88,
    );
    let third_host_ref =
        ThreadReference::remote("wb-host-c", "thr-c3", "第三方主机", HarnessKind::Pi);

    let normalized = normalize_references_for_remote_host(
        vec![caller_local_pinned, target_host_pinned, third_host_ref],
        "wb-host-a",
        "wb-host-b",
    );
    assert_eq!(normalized.len(), 3);
    assert_eq!(normalized[0].host_id.as_deref(), Some("wb-host-a"));
    assert_eq!(normalized[0].pinned_item_seq, Some(17));
    assert_eq!(normalized[0].canonical_uri(), "thread://wb-host-a/thr-a1");

    // Reference targeting host-b becomes local on host-b so host-b's harness reads it locally.
    assert_eq!(normalized[1].host_id, None);
    assert_eq!(normalized[1].pinned_item_seq, Some(88));
    assert_eq!(normalized[1].canonical_uri(), "thread://thr-b2");

    // Third-party host reference stays intact.
    assert_eq!(normalized[2].host_id.as_deref(), Some("wb-host-c"));
    assert_eq!(normalized[2].canonical_uri(), "thread://wb-host-c/thr-c3");

    // Legacy error classifier matches deny_unknown_fields for `references` only.
    assert!(is_legacy_unknown_references_field_error(&PeerRpcError::new(
        400,
        "unknown_field",
        "unknown field `references`, expected one of `shared_workspace_id`, `thread_id`, `message`, `annotations`",
    )));
    assert!(is_legacy_unknown_references_field_error(&PeerRpcError::new(
        400,
        "invalid_payload",
        "unknown field `references`, expected one of `shared_workspace_id`",
    )));
    assert!(!is_legacy_unknown_references_field_error(&PeerRpcError::new(
        400,
        "invalid_payload",
        "thread_send message must not be empty",
    )));
    assert!(!is_legacy_unknown_references_field_error(&PeerRpcError::new(
        403,
        "permission_denied",
        "references forbidden",
    )));

    // Legacy fallback builders inline the referenced thread block, clear `references` (omitted on wire),
    // and keep `annotations` structured without duplicating them.
    let ann = DraftAnnotation::new("a-1", "msg-1", 0..5, "hello", "note");
    let create_params = RemoteCreateThreadParams {
        shared_workspace_id: "sws-legacy".into(),
        harness: HarnessKind::Codex,
        model_id: Some("gpt-5.4".into()),
        thinking_level: None,
        first_prompt: "请修复 bug".into(),
        client_op_id: None,
        references: normalized.clone(),
        annotations: vec![ann.clone()],
        creation_intent: None,
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
        permission_mode: None,
    };
    let create_fallback = build_legacy_create_thread_params_with_inlined_references(&create_params);
    assert!(create_fallback.references.is_empty());
    assert_eq!(create_fallback.annotations, vec![ann.clone()]);
    assert!(create_fallback.first_prompt.contains("[Referenced Threads (on-demand read only)]"));
    assert!(create_fallback.first_prompt.contains("thread://wb-host-a/thr-a1"));
    assert!(create_fallback.first_prompt.contains("[pinned item_seq=#17]"));
    assert!(create_fallback.first_prompt.contains("请修复 bug"));
    let create_fallback_json = serde_json::to_string(&create_fallback).unwrap();
    assert!(!create_fallback_json.contains("\"references\""));

    let send_params = RemoteThreadSendParams {
        shared_workspace_id: Some("sws-legacy".into()),
        thread_id: "thr-1".into(),
        message: "补充上下文".into(),
        references: normalized,
        annotations: vec![ann.clone()],
        steer: false,
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
    };
    let send_fallback = build_legacy_thread_send_params_with_inlined_references(&send_params);
    assert!(send_fallback.references.is_empty());
    assert_eq!(send_fallback.annotations, vec![ann]);
    assert!(send_fallback.message.contains("[Referenced Threads (on-demand read only)]"));
    assert!(send_fallback.message.contains("thread://thr-b2"));
    assert!(send_fallback.message.contains("补充上下文"));
    let send_fallback_json = serde_json::to_string(&send_fallback).unwrap();
    assert!(!send_fallback_json.contains("\"references\""));
}

#[test]
fn wo210_create_thread_and_thread_send_persist_references_and_dispatch_prompt() {
    let dir = wo210_temp_dir("rpc-persist-dispatch");
    let captured_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let codex_factory = make_capturing_codex_factory(Arc::clone(&captured_prompts));

    let server = spawn_peer_node(&dir, "server", Some(codex_factory));
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_project_id, sws_id) =
        open_shared_workspace(&server, &dir.join("ws-wo210"), "sws-wo210-refs");
    set_peer_grant(
        &server,
        &client_node.host_id,
        0,
        true,
        &[],
        PeerCapabilities::all(),
    );

    let ref_from_caller = ThreadReference::remote(
        client_node.host_id.clone(),
        "thr-caller-ref-1",
        "主控端根因分析",
        HarnessKind::Codex,
    );
    let ref_on_server_pinned = ThreadReference::remote_pinned(
        server.host_id.clone(),
        "thr-server-ref-2",
        "宿主机历史排查",
        HarnessKind::Agy,
        42,
    );
    let ref_followup = ThreadReference::remote_pinned(
        client_node.host_id.clone(),
        "thr-caller-ref-3",
        "补充日志会话",
        HarnessKind::Pi,
        9,
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let created_tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client_node, &server).await;

        // 1. Capabilities advertise `thread_references_v1`.
        let caps = rpc
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: false,
            })
            .await
            .expect("get_capabilities");
        assert!(
            caps.features.iter().any(|f| f == FEATURE_THREAD_REFERENCES_V1),
            "expected {FEATURE_THREAD_REFERENCES_V1} in capabilities.features, got {:?}",
            caps.features
        );

        // 2. METHOD_CREATE_THREAD persists structured `UserMessage.references` and formats harness prompt.
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "请结合引用会话修复远端引用丢弃".into(),
                client_op_id: Some("op-wo210-create".into()),
                references: vec![ref_from_caller.clone(), ref_on_server_pinned.clone()],
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("create_thread with references must succeed");

        // Wait for Turn 1 to reach the mock Codex harness and complete.
        let prompts_after_create =
            wait_for_captured_prompts(&captured_prompts, 1, Duration::from_secs(5));
        assert!(
            prompts_after_create[0].contains("[Referenced Threads (on-demand read only)]"),
            "dispatched create_thread prompt must include reference block: {}",
            prompts_after_create[0]
        );
        assert!(
            prompts_after_create[0].contains(&format!(
                "thread://{}/thr-caller-ref-1",
                client_node.host_id
            )),
            "dispatched prompt must include caller remote URI: {}",
            prompts_after_create[0]
        );
        assert!(
            prompts_after_create[0].contains("thread://thr-server-ref-2 [pinned item_seq=#42]"),
            "callee-local ref must normalize to local URI with pinned seq: {}",
            prompts_after_create[0]
        );
        assert!(prompts_after_create[0].contains("请结合引用会话修复远端引用丢弃"));

        // 3. METHOD_THREAD_SEND persists structured `UserMessage.references` and formats harness prompt.
        let send_resp = rpc
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created.thread_id.clone(),
                message: "再看一下这条补充日志".into(),
                references: vec![ref_followup.clone()],
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
            })
            .await
            .expect("thread_send with references must succeed");
        assert_eq!(send_resp["ok"], json!(true));

        let prompts_after_send =
            wait_for_captured_prompts(&captured_prompts, 2, Duration::from_secs(5));
        assert!(
            prompts_after_send[1].contains("[Referenced Threads (on-demand read only)]"),
            "dispatched thread_send prompt must include reference block: {}",
            prompts_after_send[1]
        );
        assert!(
            prompts_after_send[1].contains(&format!(
                "thread://{}/thr-caller-ref-3 [pinned item_seq=#9]",
                client_node.host_id
            )),
            "dispatched follow-up prompt must include referenced URI + pinned seq: {}",
            prompts_after_send[1]
        );
        assert!(prompts_after_send[1].contains("再看一下这条补充日志"));

        // 4. Transcript snapshot over Peer RPC projects UserMessage.references verbatim for remote UIs.
        let snapshot = rpc
            .thread_transcript_snapshot(&ThreadTranscriptSnapshotParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created.thread_id.clone(),
                before_seq: None,
                after_seq: None,
                limit: Some(20),
                ack_subscription_id: None,
            })
            .await
            .expect("thread_transcript_snapshot");
        let user_msgs: Vec<(&str, &[ThreadReference])> = snapshot
            .items
            .iter()
            .filter_map(|entry| match &entry.item {
                TranscriptItem::UserMessage {
                    content,
                    references,
                    ..
                } => Some((content.as_str(), references.as_slice())),
                _ => None,
            })
            .collect();
        assert_eq!(user_msgs.len(), 2, "expected 2 user messages in snapshot");
        assert_eq!(user_msgs[0].0, "请结合引用会话修复远端引用丢弃");
        assert_eq!(user_msgs[0].1.len(), 2);
        assert_eq!(
            user_msgs[0].1[0].host_id.as_deref(),
            Some(client_node.host_id.as_str())
        );
        assert_eq!(user_msgs[0].1[0].thread_id, "thr-caller-ref-1");
        assert_eq!(user_msgs[0].1[1].host_id, None);
        assert_eq!(user_msgs[0].1[1].thread_id, "thr-server-ref-2");
        assert_eq!(user_msgs[0].1[1].pinned_item_seq, Some(42));

        assert_eq!(user_msgs[1].0, "再看一下这条补充日志");
        assert_eq!(user_msgs[1].1.len(), 1);
        assert_eq!(user_msgs[1].1[0].thread_id, "thr-caller-ref-3");
        assert_eq!(user_msgs[1].1[0].pinned_item_seq, Some(9));

        created.thread_id
    });

    // 5. Verify host SQLite persisted clean UserMessage.content + structured UserMessage.references.
    let db = WorkbenchDb::open(&server.db_path).expect("open server db");
    let page = db.load_transcript_tail(&created_tid, 20).expect("load tail");
    let stored_users: Vec<(String, Vec<ThreadReference>)> = page
        .items
        .into_iter()
        .filter_map(|entry| match entry.item {
            TranscriptItem::UserMessage {
                content,
                references,
                ..
            } => Some((content, references)),
            _ => None,
        })
        .collect();
    assert_eq!(stored_users.len(), 2);
    assert_eq!(stored_users[0].0, "请结合引用会话修复远端引用丢弃");
    assert_eq!(stored_users[0].1.len(), 2);
    assert_eq!(stored_users[1].0, "再看一下这条补充日志");
    assert_eq!(stored_users[1].1.len(), 1);
    assert_eq!(stored_users[1].1[0].thread_id, "thr-caller-ref-3");

    server.handle.shutdown();
    client_node.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo210_ui_command_create_and_send_remote_thread_end_to_end_preserves_references() {
    let dir = wo210_temp_dir("ui-command-e2e");
    let captured_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let codex_factory = make_capturing_codex_factory(Arc::clone(&captured_prompts));

    let server = spawn_peer_node(&dir, "server", Some(codex_factory));
    let caller = spawn_peer_node(&dir, "caller", None);
    mutually_pair(&server, &caller);

    let (_project_id, sws_id) =
        open_shared_workspace(&server, &dir.join("ws-e2e"), "sws-wo210-e2e");
    set_peer_grant(
        &server,
        &caller.host_id,
        0,
        true,
        &[],
        PeerCapabilities::all(),
    );

    let caller_local_ref =
        ThreadReference::local_pinned("thr-local-src", "本机原始问题", HarnessKind::Codex, 5);
    caller
        .handle
        .try_send(UiCommand::CreateRemoteThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.4".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
            first_prompt: "通过 UI 命令新建远端带引用会话".into(),
            references: vec![caller_local_ref],
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            submission_id: "sub-wo210-create-1".into(),
        })
        .unwrap();

    let (opened_tid, opened_user_refs) =
        recv_matching(&caller.handle, Duration::from_secs(8), |ev| match ev {
            CoreEvent::RemoteThreadOpened {
                host_id,
                thread,
                snapshot,
                ..
            } if host_id == server.host_id => {
                let refs = snapshot
                    .items
                    .iter()
                    .find_map(|entry| match &entry.item {
                        TranscriptItem::UserMessage {
                            content,
                            references,
                            ..
                        } if content == "通过 UI 命令新建远端带引用会话" => {
                            Some(references.clone())
                        }
                        _ => None,
                    });
                Some((thread.thread_id, refs))
            }
            _ => None,
        });
    let opened_refs = opened_user_refs.expect("RemoteThreadOpened must carry UserMessage with references");
    assert_eq!(opened_refs.len(), 1);
    assert_eq!(opened_refs[0].host_id.as_deref(), Some(caller.host_id.as_str()));
    assert_eq!(opened_refs[0].thread_id, "thr-local-src");
    assert_eq!(opened_refs[0].pinned_item_seq, Some(5));

    let prompts_1 = wait_for_captured_prompts(&captured_prompts, 1, Duration::from_secs(5));
    assert!(prompts_1[0].contains(&format!(
        "thread://{}/thr-local-src [pinned item_seq=#5]",
        caller.host_id
    )));

    // Follow-up send via UiCommand::SendRemoteThreadPrompt carrying a target-host reference!
    let target_ref =
        ThreadReference::remote(server.host_id.clone(), "thr-srv-ctx", "远端同机上下文", HarnessKind::Agy);
    caller
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: server.host_id.clone(),
            thread_id: opened_tid.clone(),
            shared_workspace_id: Some(sws_id),
            content: "追问携带同机引用".into(),
            references: vec![target_ref],
            steer: false,
            draft_key: format!("remote:{}:{}", server.host_id, opened_tid),
            draft_version: 1,
            submission_id: "sub-wo210-send-1".into(),
        })
        .unwrap();

    recv_matching(&caller.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemotePromptSubmitted {
            host_id,
            thread_id,
            ..
        } if host_id == server.host_id && thread_id == opened_tid => Some(()),
        _ => None,
    });

    let prompts_2 = wait_for_captured_prompts(&captured_prompts, 2, Duration::from_secs(5));
    assert!(prompts_2[1].contains("thread://thr-srv-ctx"));
    assert!(prompts_2[1].contains("追问携带同机引用"));

    let db = WorkbenchDb::open(&server.db_path).expect("open server db");
    let page = db.load_transcript_tail(&opened_tid, 10).expect("load tail");
    let followup = page.items.iter().find_map(|entry| match &entry.item {
        TranscriptItem::UserMessage {
            content,
            references,
            ..
        } if content == "追问携带同机引用" => Some(references.clone()),
        _ => None,
    });
    let followup_refs = followup.expect("follow-up UserMessage must exist in host SQLite");
    assert_eq!(followup_refs.len(), 1);
    assert_eq!(followup_refs[0].host_id, None);
    assert_eq!(followup_refs[0].thread_id, "thr-srv-ctx");

    server.handle.shutdown();
    caller.handle.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
