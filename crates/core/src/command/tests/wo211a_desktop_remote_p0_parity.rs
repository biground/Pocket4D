use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use image::{ImageFormat as RasterFormat, Rgba, RgbaImage};
use serde_json::json;

use super::super::remote_views::create_remote_thread_with_fallback;
use super::super::*;
use crate::model::{
    CODEX_MODE_ASK, CODEX_MODE_FULL_ACCESS, FilePathAttachment, HarnessKind, ImageAttachment,
    ThinkingLevel, TranscriptItem, attachments_dir_for_db_path, ingest_image_bytes, sha256_hex,
};
use crate::peer::{
    FEATURE_ATTACHMENT_UPLOAD_V1, FEATURE_REMOTE_PERMISSION_MODE_V1, HostIdentity,
    LivePeerTrustStore, METHOD_CREATE_THREAD, METHOD_DELEGATE_START, METHOD_UPDATE_THREAD_CONFIG,
    PeerCapabilities, PeerGrantDraft, PeerMtlsConnector, PeerRpcClient, RemoteCreateThreadParams,
    RemoteGetCapabilitiesParams, RemoteThreadSendParams, RemoteUpdateThreadConfigParams,
    RemoteUploadAttachmentBeginParams, RemoteUploadAttachmentChunkParams,
    RemoteUploadAttachmentCommitParams, RemoteUploadPurpose, ThreadTranscriptSnapshotParams,
    TrustedPeer, audit_remote_json_value, audit_remote_json_value_for_method,
};
use crate::store::{WorkbenchDb, unix_epoch_ms};

static WO211A_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn wo211a_temp_dir(tag: &str) -> PathBuf {
    let seq = WO211A_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "gpui-wb-wo211a-{tag}-{}-{seq}-{}",
        std::process::id(),
        unix_epoch_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create wo211a temp dir");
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

fn make_test_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_pixel(width, height, Rgba(rgba));
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), RasterFormat::Png)
        .expect("encode test png");
    out
}

struct Wo211aPeerNode {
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
) -> Wo211aPeerNode {
    spawn_peer_node_with_factories(dir, name, codex_factory, None)
}

fn spawn_peer_node_with_factories(
    dir: &Path,
    name: &str,
    codex_factory: Option<CodexClientFactory>,
    agy_factory: Option<AgyClientFactory>,
) -> Wo211aPeerNode {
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
    let handle = if codex_factory.is_some() || agy_factory.is_some() {
        CoreRuntime::spawn_file_with_all_factories(
            db_path.clone(),
            cfg,
            codex_factory,
            None,
            agy_factory,
        )
    } else {
        CoreRuntime::spawn_file(db_path.clone(), cfg)
    };
    let (host_id, listen_addr) = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerServerStarted {
            host_id,
            listen_addr,
        } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
        _ => None,
    });
    Wo211aPeerNode {
        handle,
        host_id,
        listen_addr,
        identity_dir,
        db_path,
    }
}

fn make_capturing_agy_factory_with_rejected_modes(
    captured_set_modes: Arc<Mutex<Vec<(String, String)>>>,
    rejected_modes: Arc<Mutex<std::collections::HashSet<String>>>,
) -> AgyClientFactory {
    let session_seq = Arc::new(AtomicU64::new(1));
    let msg_seq = Arc::new(AtomicU64::new(1));
    Arc::new(move |req: &AgySessionLaunchRequest| {
        let cap_modes = Arc::clone(&captured_set_modes);
        let rej_modes = Arc::clone(&rejected_modes);
        let sess_seq = Arc::clone(&session_seq);
        let m_seq = Arc::clone(&msg_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("agy c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("agy s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-mock-agy", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = sess_seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-wo211a-sess-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" },
                                            { "id": "auto", "name": "Auto" }
                                        ]
                                    }
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        active_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-wo211a-loaded")
                            .to_string();
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" },
                                            { "id": "auto", "name": "Auto" }
                                        ]
                                    }
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mode_id = params["modeId"].as_str().unwrap_or("").to_string();
                        let should_reject = rej_modes.lock().unwrap().contains(&mode_id);
                        cap_modes.lock().unwrap().push((sid, mode_id.clone()));
                        if let Some(id_val) = id {
                            if should_reject {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id_val,
                                        "error": {
                                            "code": -32001,
                                            "message": format!("mock ACP rejected mode '{mode_id}'")
                                        }
                                    }),
                                );
                            } else {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                            }
                        }
                    }
                    "session/prompt" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mid = format!("agy-msg-{}", m_seq.fetch_add(1, Ordering::SeqCst));
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "messageId": mid,
                                        "content": { "type": "text", "text": "agy mock ok" }
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn", "messageId": mid }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    })
}

#[derive(Debug, Clone)]
struct CapturedCodexLaunch {
    thread_start_approval_policy: Option<String>,
    thread_start_sandbox: Option<String>,
    turn_start_approval_policy: Option<String>,
    turn_start_sandbox_type: Option<String>,
}

fn make_policy_capturing_codex_factory(
    captured: Arc<Mutex<Vec<CapturedCodexLaunch>>>,
) -> CodexClientFactory {
    let turn_seq = Arc::new(AtomicU64::new(1));
    Arc::new(move || {
        let cap = Arc::clone(&captured);
        let turns = Arc::clone(&turn_seq);
        let (c2s_read, c2s_write) = std::io::pipe().unwrap();
        let (s2c_read, s2c_write) = std::io::pipe().unwrap();
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut last_thread_start: (Option<String>, Option<String>) = (None, None);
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
                                "userAgent": "mock-codex/wo211a",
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
                                        "description": "mock vision model",
                                        "defaultReasoningEffort": "high",
                                        "supportedReasoningEfforts": ["low", "medium", "high"],
                                        "inputModalities": ["text", "image"],
                                        "isDefault": true,
                                        "hidden": false
                                    }
                                ],
                                "nextCursor": null
                            }
                        }),
                    ),
                    "thread/start" => {
                        let ap = msg["params"]["approvalPolicy"]
                            .as_str()
                            .map(str::to_string);
                        let sb = msg["params"]["sandbox"].as_str().map(str::to_string);
                        last_thread_start = (ap, sb);
                        let tid = format!("codex-wo211a-thr-{}", turns.fetch_add(1, Ordering::SeqCst));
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
                        let turn_id = format!("turn-wo211a-{}", turns.fetch_add(1, Ordering::SeqCst));
                        let turn_ap = msg["params"]["approvalPolicy"]
                            .as_str()
                            .map(str::to_string);
                        let turn_sb_type = msg["params"]["sandboxPolicy"]["type"]
                            .as_str()
                            .map(str::to_string);
                        cap.lock().unwrap().push(CapturedCodexLaunch {
                            thread_start_approval_policy: last_thread_start.0.clone(),
                            thread_start_sandbox: last_thread_start.1.clone(),
                            turn_start_approval_policy: turn_ap,
                            turn_start_sandbox_type: turn_sb_type,
                        });
                        send(
                            &mut w,
                            json!({
                                "id": id.unwrap(),
                                "result": { "turn": { "id": turn_id, "status": "inProgress", "items": [] } }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "method": "turn/completed",
                                "params": {
                                    "threadId": msg["params"]["threadId"],
                                    "turn": { "id": turn_id, "status": "completed", "items": [] }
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

fn mutually_pair(a: &Wo211aPeerNode, b: &Wo211aPeerNode) {
    a.handle
        .try_send(UiCommand::GeneratePairingCode {
            display_name: "Host-A".to_string(),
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
            display_name: "Host-B".to_string(),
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

fn open_shared_workspace(host: &Wo211aPeerNode, ws_path: &Path, sws_id: &str) -> (String, String) {
    std::fs::create_dir_all(ws_path).expect("create workspace dir");
    host.handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_path.to_string_lossy().to_string(),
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
    let enabled_sws = recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SharedWorkspaceUpdated { workspace, .. }
            if workspace.project_id == project_id && workspace.enabled =>
        {
            Some(workspace.shared_workspace_id)
        }
        _ => None,
    });
    (project_id, enabled_sws)
}

fn set_peer_grant(host: &Wo211aPeerNode, peer_id: &str, caps: PeerCapabilities) {
    let mut allowed_models = BTreeMap::new();
    allowed_models.insert(HarnessKind::Codex, vec!["gpt-5.4".to_string()]);
    allowed_models.insert(
        HarnessKind::Agy,
        vec![
            "gemini-3-pro".to_string(),
            "gemini-3-flash".to_string(),
            "claude-sonnet-4-5".to_string(),
        ],
    );
    allowed_models.insert(HarnessKind::OpenCode, vec!["deepseek-r1".to_string()]);
    allowed_models.insert(HarnessKind::QwenCode, vec!["qwen-coder".to_string()]);
    let draft = PeerGrantDraft {
        allow_all_workspaces: true,
        allowed_workspace_ids: Vec::new(),
        allowed_harnesses: vec![
            HarnessKind::Codex,
            HarnessKind::Agy,
            HarnessKind::OpenCode,
            HarnessKind::QwenCode,
        ],
        allowed_models,
        capabilities: caps,
        expires_at_ms: None,
    };
    host.handle
        .try_send(UiCommand::UpdatePeerGrant {
            peer_id: peer_id.to_string(),
            expected_version: 0,
            draft,
        })
        .unwrap();
    recv_matching(&host.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PeerGrantUpdated { grant } if grant.peer_id == peer_id => Some(()),
        _ => None,
    });
}

async fn connect_rpc_client(client_node: &Wo211aPeerNode, server_node: &Wo211aPeerNode) -> PeerRpcClient {
    let client_id = HostIdentity::load_or_generate(&client_node.identity_dir).expect("client id");
    let server_id = HostIdentity::load_or_generate(&server_node.identity_dir).expect("server id");
    let trust = LivePeerTrustStore::new();
    trust
        .upsert_active_peer(TrustedPeer {
            host_id: server_node.host_id.clone(),
            cert_sha256: server_id.cert_sha256().to_string(),
            display_name: "Server".to_string(),
        })
        .expect("upsert trusted server");
    let connector = PeerMtlsConnector::new(client_id, Arc::new(trust));
    PeerRpcClient::connect_tcp(
        &connector,
        &server_node.host_id,
        &server_node.listen_addr.to_string(),
    )
    .await
    .expect("mTLS connect")
}

#[test]
fn wo211a_remote_create_thread_params_serde_wire_compat_and_policy_gate() {
    let img = ImageAttachment {
        id: "img-1".into(),
        rel_path: "img-abc123.png".into(),
        mime_type: "image/png".into(),
        byte_len: 1234,
        width: 100,
        height: 80,
        sha256: "a".repeat(64),
        file_name: Some("screen.png".into()),
    };
    let file = FilePathAttachment {
        path: "remote-uploads/u1-report.txt".into(),
        is_dir: false,
    };

    // 1. Populated fields roundtrip cleanly and serialize `file_attachments` with `file_path`
    //    (NEVER `"path"`, keeping `FORBIDDEN_REMOTE_FIELDS` satisfied!).
    let full = RemoteCreateThreadParams {
        shared_workspace_id: "sws-wo211a".into(),
        harness: HarnessKind::Codex,
        model_id: Some("gpt-5.4".into()),
        thinking_level: Some(ThinkingLevel::High),
        first_prompt: "请看附图与附件".into(),
        client_op_id: Some("op-1".into()),
        references: Vec::new(),
        annotations: Vec::new(),
        creation_intent: Some("interactive".into()),
        image_attachments: vec![img.clone()],
        file_attachments: vec![file.clone()],
        permission_mode: Some(CODEX_MODE_FULL_ACCESS.into()),
    };
    let full_val = serde_json::to_value(&full).expect("serialize full params");
    let full_json = serde_json::to_string(&full).expect("serialize full json");
    assert!(full_json.contains("\"image_attachments\""));
    assert!(full_json.contains("\"file_attachments\""));
    assert!(full_json.contains("\"file_path\""));
    assert!(!full_json.contains("\"path\":"));
    assert!(full_json.contains("\"permission_mode\":\"codex-full-access\""));

    // Method-scoped audit allows top-level `permission_mode` on `create_thread` & `update_thread_config`,
    // while strictly rejecting it on `delegate_start` and in general `audit_remote_json_value`!
    audit_remote_json_value_for_method(METHOD_CREATE_THREAD, &full_val)
        .expect("create_thread top-level permission_mode allowed");
    let update_val = serde_json::to_value(&RemoteUpdateThreadConfigParams {
        shared_workspace_id: Some("sws-wo211a".into()),
        thread_id: "thr-1".into(),
        model_id: None,
        thinking_level: None,
        permission_mode: Some(CODEX_MODE_ASK.into()),
    })
    .unwrap();
    audit_remote_json_value_for_method(METHOD_UPDATE_THREAD_CONFIG, &update_val)
        .expect("update_thread_config top-level permission_mode allowed");
    assert!(
        audit_remote_json_value_for_method(METHOD_DELEGATE_START, &full_val).is_err(),
        "delegate_start MUST still forbid permission_mode"
    );
    assert!(
        audit_remote_json_value(&full_val).is_err(),
        "default audit_remote_json_value MUST still forbid permission_mode"
    );

    let decoded: RemoteCreateThreadParams =
        serde_json::from_str(&full_json).expect("roundtrip decode");
    assert_eq!(decoded, full);

    // 2. Empty/None fields MUST be omitted on the wire for strict compatibility with legacy hosts.
    let plain = RemoteCreateThreadParams {
        shared_workspace_id: "sws-wo211a".into(),
        harness: HarnessKind::Codex,
        model_id: None,
        thinking_level: None,
        first_prompt: "plain prompt".into(),
        client_op_id: None,
        references: Vec::new(),
        annotations: Vec::new(),
        creation_intent: None,
        image_attachments: Vec::new(),
        file_attachments: Vec::new(),
        permission_mode: None,
    };
    let plain_json = serde_json::to_string(&plain).expect("serialize plain");
    assert!(!plain_json.contains("image_attachments"));
    assert!(!plain_json.contains("file_attachments"));
    assert!(!plain_json.contains("permission_mode"));

    let plain_update = RemoteUpdateThreadConfigParams {
        shared_workspace_id: None,
        thread_id: "thr-1".into(),
        model_id: Some("gpt-5.4".into()),
        thinking_level: None,
        permission_mode: None,
    };
    let plain_update_json = serde_json::to_string(&plain_update).expect("serialize plain update");
    assert!(!plain_update_json.contains("permission_mode"));
}

#[test]
fn wo211a_create_thread_persists_permission_mode_before_codex_launch_and_rejects_non_agy_skip() {
    let dir = wo211a_temp_dir("perm-create");
    let captured = Arc::new(Mutex::new(Vec::<CapturedCodexLaunch>::new()));
    let server = spawn_peer_node(
        &dir,
        "server",
        Some(make_policy_capturing_codex_factory(Arc::clone(&captured))),
    );
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_project_id, sws_id) = open_shared_workspace(&server, &dir.join("ws"), "sws-perm");
    set_peer_grant(&server, &client_node.host_id, PeerCapabilities::all());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let created_tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client_node, &server).await;

        // Capabilities advertise `remote_permission_mode_v1`.
        let caps = rpc
            .get_capabilities(&RemoteGetCapabilitiesParams {
                shared_workspace_id: Some(sws_id.clone()),
                refresh: false,
            })
            .await
            .expect("get_capabilities");
        assert!(
            caps.features
                .iter()
                .any(|f| f == FEATURE_REMOTE_PERMISSION_MODE_V1),
            "expected {FEATURE_REMOTE_PERMISSION_MODE_V1} in capabilities: {:?}",
            caps.features
        );
        assert!(
            caps.features.iter().any(|f| f == FEATURE_ATTACHMENT_UPLOAD_V1),
            "expected {FEATURE_ATTACHMENT_UPLOAD_V1} in capabilities"
        );

        // 1. Non-Agy ACP (OpenCode & QwenCode) MUST reject `dangerously-skip-permissions`.
        for (harness, model) in [
            (HarnessKind::OpenCode, "deepseek-r1"),
            (HarnessKind::QwenCode, "qwen-coder"),
        ] {
            let err = rpc
                .create_thread(&RemoteCreateThreadParams {
                    shared_workspace_id: sws_id.clone(),
                    harness,
                    model_id: Some(model.into()),
                    thinking_level: None,
                    first_prompt: "try skip perms on non-agy".into(),
                    client_op_id: None,
                    references: Vec::new(),
                    annotations: Vec::new(),
                    creation_intent: Some("interactive".into()),
                    image_attachments: Vec::new(),
                    file_attachments: Vec::new(),
                    permission_mode: Some("dangerously-skip-permissions".into()),
                })
                .await
                .expect_err("non-Agy ACP must reject dangerously-skip-permissions");
            assert_eq!(err.status_code, 400);
            assert_eq!(err.code, "invalid_payload");
        }

        // 2. Codex create_thread with `codex-full-access` persists mode BEFORE harness launch
        //    so Turn 1 receives `approvalPolicy=never` and `sandbox=danger-full-access` immediately!
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "run with full access on turn 1".into(),
                client_op_id: Some("op-full-access".into()),
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some(CODEX_MODE_FULL_ACCESS.into()),
            })
            .await
            .expect("create_thread codex-full-access");
        assert_eq!(
            created.permission_mode.as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );
        created.thread_id
    });

    // Wait for mock Codex to receive `thread/start` + `turn/start`.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !captured.lock().unwrap().is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let launches = captured.lock().unwrap().clone();
    assert!(!launches.is_empty(), "mock Codex must have received Turn 1");
    assert_eq!(
        launches[0].thread_start_approval_policy.as_deref(),
        Some("never")
    );
    assert_eq!(
        launches[0].thread_start_sandbox.as_deref(),
        Some("danger-full-access")
    );
    assert_eq!(
        launches[0].turn_start_approval_policy.as_deref(),
        Some("never")
    );
    assert_eq!(
        launches[0].turn_start_sandbox_type.as_deref(),
        Some("dangerFullAccess")
    );

    // Verify SQLite persisted `permission_mode = codex-full-access`.
    let db = WorkbenchDb::open(&server.db_path).expect("open server db");
    assert_eq!(
        db.get_thread_permission_mode(&created_tid).unwrap().as_deref(),
        Some(CODEX_MODE_FULL_ACCESS)
    );

    client_node.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_update_thread_config_updates_permission_mode_on_existing_thread() {
    let dir = wo211a_temp_dir("perm-update");
    let server = spawn_peer_node(&dir, "server", None);
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_project_id, sws_id) = open_shared_workspace(&server, &dir.join("ws"), "sws-upd");
    set_peer_grant(&server, &client_node.host_id, PeerCapabilities::all());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (codex_tid, oc_tid) = rt.block_on(async {
        let rpc = connect_rpc_client(&client_node, &server).await;

        let codex_created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "initial codex ask".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some(CODEX_MODE_ASK.into()),
            })
            .await
            .expect("create codex thread");

        let updated = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: codex_created.thread_id.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some(CODEX_MODE_FULL_ACCESS.into()),
            })
            .await
            .expect("update_thread_config codex permission_mode");
        assert_eq!(
            updated.permission_mode.as_deref(),
            Some(CODEX_MODE_FULL_ACCESS)
        );

        // OpenCode thread with disabled ACP adapter: MUST fail cleanly (P1-05) without mutating SQLite!
        let oc_created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::OpenCode,
                model_id: Some("deepseek-r1".into()),
                thinking_level: None,
                first_prompt: "initial opencode build".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("build".into()),
            })
            .await
            .expect("create opencode thread");
        let oc_disabled_err = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: oc_created.thread_id.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("opencode update_thread_config must fail when ACP adapter is disabled");
        assert_eq!(oc_disabled_err.status_code, 400);
        assert_eq!(oc_disabled_err.code, "adapter_unavailable");

        let oc_rejected = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: oc_created.thread_id.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some("dangerously-skip-permissions".into()),
            })
            .await
            .expect_err("opencode update_thread_config must reject dangerously-skip-permissions");
        assert_eq!(oc_rejected.status_code, 400);

        (codex_created.thread_id, oc_created.thread_id)
    });

    let db = WorkbenchDb::open(&server.db_path).expect("open server db");
    assert_eq!(
        db.get_thread_permission_mode(&codex_tid).unwrap().as_deref(),
        Some(CODEX_MODE_FULL_ACCESS)
    );
    // Disabled ACP adapter must leave original persisted permission_mode untouched (`build`, NOT `plan`).
    assert_eq!(
        db.get_thread_permission_mode(&oc_tid).unwrap().as_deref(),
        Some("build")
    );

    client_node.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_create_thread_accepts_wo195_uploads_rejects_traversal_and_fetches_remote_attachment_bytes() {
    let dir = wo211a_temp_dir("create-attachments");
    let server = spawn_peer_node(&dir, "server", None);
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_project_id, sws_id) = open_shared_workspace(&server, &dir.join("ws"), "sws-att");
    set_peer_grant(&server, &client_node.host_id, PeerCapabilities::all());

    let png_bytes = make_test_png(48, 32, [40, 120, 220, 255]);
    let png_sha = sha256_hex(&png_bytes);
    let file_bytes = b"hello wo211a remote uploaded file\nline 2\n".to_vec();
    let file_sha = sha256_hex(&file_bytes);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (created_tid, uploaded_img) = rt.block_on(async {
        let rpc = connect_rpc_client(&client_node, &server).await;

        // 1. Path traversal in `image_attachments` or `file_attachments` MUST be rejected!
        let bad_img = ImageAttachment {
            id: "evil-1".into(),
            rel_path: "../outside.png".into(),
            mime_type: "image/png".into(),
            byte_len: png_bytes.len() as u64,
            width: 48,
            height: 32,
            sha256: png_sha.clone(),
            file_name: Some("outside.png".into()),
        };
        let err_img = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                first_prompt: "evil img".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: None,
                image_attachments: vec![bad_img],
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect_err("traversal image_attachments must be rejected");
        assert_eq!(err_img.status_code, 403);
        assert_eq!(err_img.code, "path_traversal_forbidden");

        let bad_file = FilePathAttachment {
            path: r"C:\Windows\System32\drivers\etc\hosts".into(),
            is_dir: false,
        };
        let err_file = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                first_prompt: "evil file".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: None,
                image_attachments: Vec::new(),
                file_attachments: vec![bad_file],
                permission_mode: None,
            })
            .await
            .expect_err("arbitrary host path in file_attachments must be rejected");
        assert!(err_file.status_code == 400 || err_file.status_code == 403);

        // 2. Upload image & general file via WO-195 chunked RPCs, then pass both to `create_thread`.
        let img_begin = rpc
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: sws_id.clone(),
                purpose: RemoteUploadPurpose::Image,
                file_name: "capture.png".into(),
                mime_type: Some("image/png".into()),
                total_bytes: png_bytes.len() as u64,
            })
            .await
            .expect("upload image begin");
        rpc.upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
            shared_workspace_id: sws_id.clone(),
            upload_id: img_begin.upload_id.clone(),
            offset: 0,
            data_base64: STANDARD.encode(&png_bytes),
        })
        .await
        .expect("upload image chunk");
        let img_commit = rpc
            .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
                shared_workspace_id: sws_id.clone(),
                upload_id: img_begin.upload_id,
                expected_sha256: png_sha.clone(),
            })
            .await
            .expect("upload image commit");
        let host_img = img_commit.image_attachment.expect("host image descriptor");

        let file_begin = rpc
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: sws_id.clone(),
                purpose: RemoteUploadPurpose::File,
                file_name: "notes.txt".into(),
                mime_type: None,
                total_bytes: file_bytes.len() as u64,
            })
            .await
            .expect("upload file begin");
        rpc.upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
            shared_workspace_id: sws_id.clone(),
            upload_id: file_begin.upload_id.clone(),
            offset: 0,
            data_base64: STANDARD.encode(&file_bytes),
        })
        .await
        .expect("upload file chunk");
        let file_commit = rpc
            .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
                shared_workspace_id: sws_id.clone(),
                upload_id: file_begin.upload_id,
                expected_sha256: file_sha.clone(),
            })
            .await
            .expect("upload file commit");
        let host_file = file_commit.file_attachment.expect("host file descriptor");

        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "请分析上传的截图与文本文件".into(),
                client_op_id: Some("op-wo211a-media-create".into()),
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: vec![host_img.clone()],
                file_attachments: vec![host_file.clone()],
                permission_mode: None,
            })
            .await
            .expect("create_thread with WO-195 attachments succeeds");

        // Verify persisted UserMessage carries both `images` and the host-jailed uploaded file path.
        let snap = rpc
            .thread_transcript_snapshot(&ThreadTranscriptSnapshotParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: created.thread_id.clone(),
                after_seq: None,
                before_seq: None,
                limit: Some(10),
                ack_subscription_id: None,
            })
            .await
            .expect("snapshot");
        let user_msg = snap
            .items
            .iter()
            .find_map(|entry| match &entry.item {
                TranscriptItem::UserMessage {
                    content, images, ..
                } => Some((content.clone(), images.clone())),
                _ => None,
            })
            .expect("persisted UserMessage");
        assert_eq!(user_msg.1.len(), 1);
        assert_eq!(user_msg.1[0].sha256, png_sha);
        assert!(
            user_msg.0.contains("notes.txt"),
            "composed content must contain uploaded file path: {}",
            user_msg.0
        );

        (created.thread_id, user_msg.1[0].clone())
    });

    // 3. E2E `UiCommand::LoadRemoteThreadAttachmentBytes` (P0-3) fetches both thumbnail & full-res
    //    original with SHA-256 verification!
    client_node
        .handle
        .try_send(UiCommand::LoadRemoteThreadAttachmentBytes {
            host_id: server.host_id.clone(),
            shared_workspace_id: sws_id.clone(),
            thread_id: created_tid.clone(),
            attachment_rel_path: uploaded_img.rel_path.clone(),
            thumbnail: true,
            request_rel_path: uploaded_img.thumbnail_rel_path(),
            expected_sha256: None,
            expected_byte_len: None,
        })
        .unwrap();
    let thumb_bytes = recv_matching(&client_node.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadAttachmentBytesLoaded {
            host_id,
            thread_id,
            attachment_rel_path,
            thumbnail: true,
            bytes,
            error,
            ..
        } if host_id == server.host_id
            && thread_id == created_tid
            && attachment_rel_path == uploaded_img.rel_path =>
        {
            assert!(error.is_none(), "thumb load error: {error:?}");
            bytes
        }
        _ => None,
    });
    assert!(thumb_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    client_node
        .handle
        .try_send(UiCommand::LoadRemoteThreadAttachmentBytes {
            host_id: server.host_id.clone(),
            shared_workspace_id: sws_id.clone(),
            thread_id: created_tid.clone(),
            attachment_rel_path: uploaded_img.rel_path.clone(),
            thumbnail: false,
            request_rel_path: uploaded_img.rel_path.clone(),
            expected_sha256: Some(png_sha.clone()),
            expected_byte_len: Some(png_bytes.len() as u64),
        })
        .unwrap();
    let orig_bytes = recv_matching(&client_node.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadAttachmentBytesLoaded {
            host_id,
            thread_id,
            attachment_rel_path,
            thumbnail: false,
            bytes,
            error,
            ..
        } if host_id == server.host_id
            && thread_id == created_tid
            && attachment_rel_path == uploaded_img.rel_path =>
        {
            assert!(error.is_none(), "orig load error: {error:?}");
            bytes
        }
        _ => None,
    });
    assert_eq!(orig_bytes, png_bytes);

    // 4. E2E `UiCommand::CreateRemoteThread` with local image + local file auto-uploads via WO-195!
    let client_att_dir = attachments_dir_for_db_path(&client_node.db_path);
    let local_img = ingest_image_bytes(
        &client_att_dir,
        &png_bytes,
        Some("image/png"),
        Some("desktop-shot.png"),
        unix_epoch_ms(),
    )
    .expect("ingest local client image");
    let local_txt_path = dir.join("client-report.md");
    std::fs::write(&local_txt_path, &file_bytes).expect("write client report");
    let local_file = FilePathAttachment::from_path(&local_txt_path).expect("file att");

    client_node
        .handle
        .try_send(UiCommand::CreateRemoteThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: sws_id,
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.4".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some(CODEX_MODE_FULL_ACCESS.into()),
            first_prompt: "桌面端直传图片与文件新建远端会话".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![local_img],
            files: vec![local_file],
            submission_id: "sub-wo211a-e2e-create".into(),
        })
        .unwrap();
    // P1-01: Authoritative `CoreEvent::RemoteThreadCreated` MUST arrive keyed by exact `submission_id`!
    let created_event_tid = recv_matching(&client_node.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemoteThreadCreated {
            host_id,
            thread_id,
            submission_id,
            ..
        } if host_id == server.host_id && submission_id == "sub-wo211a-e2e-create" => {
            Some(thread_id)
        }
        _ => None,
    });
    let (opened_thread, opened_imgs, opened_content) =
        recv_matching(&client_node.handle, Duration::from_secs(8), |ev| match ev {
            CoreEvent::RemoteThreadOpened {
                host_id,
                thread,
                snapshot,
                ..
            } if host_id == server.host_id && thread.thread_id == created_event_tid => {
                let (content, imgs) = snapshot.items.iter().find_map(|e| match &e.item {
                    TranscriptItem::UserMessage {
                        content, images, ..
                    } => Some((content.clone(), images.clone())),
                    _ => None,
                })?;
                Some((thread, imgs, content))
            }
            _ => None,
        });
    assert_eq!(
        opened_thread.permission_mode.as_deref(),
        Some(CODEX_MODE_FULL_ACCESS)
    );
    assert_eq!(opened_imgs.len(), 1);
    assert_eq!(opened_imgs[0].sha256, png_sha);
    assert!(opened_content.contains("client-report.md"));

    client_node.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_05_update_thread_config_acp_disabled_fails_and_enabled_mock_calls_session_set_mode() {
    let dir = wo211a_temp_dir("p1-05-acp-mode");

    // 1. Disabled ACP adapter: update_thread_config MUST fail without mutating SQLite or emitting SessionModeUpdated.
    let server_disabled = spawn_peer_node_with_factories(&dir, "srv-disabled", None, None);
    let client_disabled = spawn_peer_node(&dir, "cli-disabled", None);
    mutually_pair(&server_disabled, &client_disabled);
    let (_, sws_disabled) =
        open_shared_workspace(&server_disabled, &dir.join("ws-disabled"), "sws-disabled");
    set_peer_grant(
        &server_disabled,
        &client_disabled.host_id,
        PeerCapabilities::all(),
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let disabled_tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client_disabled, &server_disabled).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_disabled.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: None,
                first_prompt: "agy disabled check".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create agy thread on disabled server");
        let err = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_disabled.clone()),
                thread_id: created.thread_id.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("disabled ACP adapter MUST reject permission_mode switch");
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "adapter_unavailable");
        created.thread_id
    });

    // Drain any buffered events on server_disabled and assert ZERO SessionModeUpdated for disabled_tid.
    let mut saw_mode_updated = false;
    while let Some(seq) = server_disabled.handle.recv_event_timeout(Duration::from_millis(80)) {
        if let CoreEvent::SessionModeUpdated { thread_id, .. } = seq.event
            && thread_id == disabled_tid
        {
            saw_mode_updated = true;
        }
    }
    assert!(
        !saw_mode_updated,
        "disabled ACP adapter MUST NOT emit SessionModeUpdated"
    );
    let db_disabled = WorkbenchDb::open(&server_disabled.db_path).expect("open disabled db");
    assert_eq!(
        db_disabled
            .get_thread_permission_mode(&disabled_tid)
            .unwrap()
            .as_deref(),
        Some("default"),
        "disabled ACP adapter MUST NOT write new permission_mode to SQLite"
    );
    client_disabled.handle.shutdown_sync();
    server_disabled.handle.shutdown_sync();

    // 2. Enabled capturing ACP mock:
    //    (a) Valid `session/set_mode` ("plan") succeeds, persists SQLite, updates `agy_current_modes`,
    //        and emits `SessionModeUpdated`;
    //    (b) Invalid mode is rejected before calling `session/set_mode`;
    //    (c) P1-R2-02: Real ACP JSON-RPC rejection on a valid mode ("auto") inside a COMBINED
    //        `{ model_id, thinking_level, permission_mode }` request MUST fail atomically:
    //        - ACP mock genuinely received `session/set_mode("auto")` and returned JSON-RPC error;
    //        - RPC returns error;
    //        - DB `model_id`, `thinking_level`, and `permission_mode` are ALL untouched;
    //        - In-memory `agy_current_modes` remains `"plan"` (untouched);
    //        - ZERO `ThreadConfigUpdated` or `SessionModeUpdated` events are emitted!
    let captured_set_modes = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let rejected_modes = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    rejected_modes.lock().unwrap().insert("auto".to_string());
    let agy_factory = make_capturing_agy_factory_with_rejected_modes(
        Arc::clone(&captured_set_modes),
        Arc::clone(&rejected_modes),
    );
    let server_enabled =
        spawn_peer_node_with_factories(&dir, "srv-enabled", None, Some(agy_factory));
    let client_enabled = spawn_peer_node(&dir, "cli-enabled", None);
    mutually_pair(&server_enabled, &client_enabled);
    let (ws_enabled_proj_id, sws_enabled) =
        open_shared_workspace(&server_enabled, &dir.join("ws-enabled"), "sws-enabled");
    set_peer_grant(
        &server_enabled,
        &client_enabled.host_id,
        PeerCapabilities::all(),
    );

    let enabled_tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_enabled.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "agy enabled check".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create agy thread on enabled server");
        created.thread_id
    });
    // P1-R8-01: Wait for Turn 1 to settle before issuing live mode updates (active turns now
    // strictly return 409 for all live ACP config/mode mutations).
    recv_matching(&server_enabled.handle, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: crate::model::ThreadRunState::Completed,
                ..
            } if thread_id == enabled_tid => Some(()),
            _ => None,
        }
    });
    rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        let updated = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_enabled.clone()),
                thread_id: enabled_tid.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect("enabled ACP mock must apply plan mode");
        assert_eq!(updated.permission_mode.as_deref(), Some("plan"));

        let count_after_valid = captured_set_modes.lock().unwrap().len();
        let invalid_err = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_enabled.clone()),
                thread_id: enabled_tid.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some("nonexistent-bogus-mode".into()),
            })
            .await
            .expect_err("invalid ACP mode must be rejected");
        assert_eq!(invalid_err.status_code, 400);
        assert_eq!(
            captured_set_modes.lock().unwrap().len(),
            count_after_valid,
            "invalid mode must not call session/set_mode"
        );
    });

    assert!(
        captured_set_modes
            .lock()
            .unwrap()
            .iter()
            .any(|(_, mode)| mode == "plan"),
        "expected ACP mock to capture session/set_mode('plan'), got: {:?}",
        captured_set_modes.lock().unwrap()
    );
    recv_matching(&server_enabled.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SessionModeUpdated { thread_id, mode_id }
            if thread_id == enabled_tid && mode_id == "plan" =>
        {
            Some(())
        }
        _ => None,
    });
    // Drain any prior events before running the P1-R2-02 atomic rejection test.
    while server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(60))
        .is_some()
    {}
    assert_eq!(
        server_enabled
            .handle
            .test_agy_current_mode(&enabled_tid)
            .as_deref(),
        Some("plan"),
        "precondition: in-memory agy_current_modes must be 'plan'"
    );

    // P1-R2-02: Combined `{ model_id, thinking_level, permission_mode: "auto" }` where ACP mock
    // genuinely receives `session/set_mode("auto")` and rejects it with a JSON-RPC error.
    let reject_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_enabled.clone()),
            thread_id: enabled_tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("ACP JSON-RPC rejection on valid mode 'auto' MUST fail combined config update")
    });
    assert_eq!(reject_err.status_code, 400);
    assert_eq!(reject_err.code, "config_update_failed");
    assert!(
        reject_err.message.contains("mock ACP rejected mode 'auto'"),
        "expected ACP rejection detail in error message, got: {}",
        reject_err.message
    );
    assert!(
        captured_set_modes
            .lock()
            .unwrap()
            .iter()
            .any(|(_, mode)| mode == "auto"),
        "ACP mock MUST have actually received session/set_mode('auto'): {:?}",
        captured_set_modes.lock().unwrap()
    );

    // Assert ZERO spurious `ThreadConfigUpdated` or `SessionModeUpdated` events were emitted.
    let mut spurious_events = Vec::new();
    while let Some(seq) = server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(120))
    {
        match &seq.event {
            CoreEvent::ThreadConfigUpdated { thread_id, .. }
            | CoreEvent::SessionModeUpdated { thread_id, .. }
                if thread_id == &enabled_tid =>
            {
                spurious_events.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        spurious_events.is_empty(),
        "P1-R2-02: rejected combined config request MUST NOT emit ThreadConfigUpdated/SessionModeUpdated, got: {spurious_events:?}"
    );

    // Assert SQLite model_id, thinking_level, AND permission_mode are ALL untouched!
    let db_enabled = WorkbenchDb::open(&server_enabled.db_path).expect("open enabled db");
    let meta_after_reject = db_enabled
        .get_thread_metadata(&enabled_tid, unix_epoch_ms())
        .unwrap()
        .expect("thread metadata must exist");
    assert_eq!(
        meta_after_reject.model_id.as_deref(),
        Some("gemini-3-pro"),
        "P1-R2-02: DB model_id must remain untouched when ACP rejects session/set_mode"
    );
    assert_eq!(
        meta_after_reject.thinking_level,
        Some(ThinkingLevel::Medium),
        "P1-R2-02: DB thinking_level must remain untouched when ACP rejects session/set_mode"
    );
    assert_eq!(
        meta_after_reject.permission_mode.as_deref(),
        Some("plan"),
        "P1-R2-02: DB permission_mode must remain 'plan' when ACP rejects session/set_mode"
    );
    assert_eq!(
        db_enabled
            .get_thread_permission_mode(&enabled_tid)
            .unwrap()
            .as_deref(),
        Some("plan")
    );
    // Assert in-memory `agy_current_modes` was NOT mutated to "auto" or cleared!
    assert_eq!(
        server_enabled
            .handle
            .test_agy_current_mode(&enabled_tid)
            .as_deref(),
        Some("plan"),
        "P1-R2-02: in-memory agy_current_modes must remain 'plan' after ACP rejection"
    );

    // P1-R3-01 (Part A): Tear down the live ACP client (simulating idle reclaim) so the next
    // `update_thread_config` triggers a real cold-resume (`session/load`) followed by ACP
    // rejecting `session/set_mode("auto")` -> MUST tear down the temporary cold-resumed client
    // and leave ZERO drift in client map, `agy_current_modes`, SQLite, or emitted events!
    server_enabled
        .handle
        .test_shutdown_agy_client_for_cold_resume(&enabled_tid);
    assert!(!server_enabled.handle.test_has_live_agy_client(&enabled_tid));
    assert_eq!(
        server_enabled.handle.test_agy_current_mode(&enabled_tid),
        None
    );
    while server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(60))
        .is_some()
    {}

    let set_modes_before_cold = captured_set_modes.lock().unwrap().len();
    let cold_reject_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_enabled.clone()),
            thread_id: enabled_tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("cold-resumed ACP rejection on 'auto' must fail")
    });
    assert_eq!(cold_reject_err.status_code, 400);
    assert_eq!(cold_reject_err.code, "config_update_failed");
    assert!(
        captured_set_modes.lock().unwrap().len() > set_modes_before_cold,
        "P1-R3-01: cold-resume must have genuinely reached session/set_mode('auto')"
    );
    assert!(
        !server_enabled.handle.test_has_live_agy_client(&enabled_tid),
        "P1-R3-01: temporary cold-resumed ACP client MUST be torn down when session/set_mode fails"
    );
    assert_eq!(
        server_enabled.handle.test_agy_current_mode(&enabled_tid),
        None,
        "P1-R3-01: in-memory agy_current_modes must remain None (no drift) after cold-resume rejection"
    );
    let mut cold_spurious_events = Vec::new();
    while let Some(seq) = server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(120))
    {
        match &seq.event {
            CoreEvent::ThreadConfigUpdated { thread_id, .. }
            | CoreEvent::SessionModeUpdated { thread_id, .. }
            | CoreEvent::NativeSessionUpdated { thread_id, .. }
                if thread_id == &enabled_tid =>
            {
                cold_spurious_events.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        cold_spurious_events.is_empty(),
        "P1-R3-01: cold-resume rejection must emit ZERO config/mode/native-session events, got: {cold_spurious_events:?}"
    );
    let meta_after_cold = db_enabled
        .get_thread_metadata(&enabled_tid, unix_epoch_ms())
        .unwrap()
        .expect("thread metadata after cold reject");
    assert_eq!(meta_after_cold.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_cold.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_after_cold.permission_mode.as_deref(), Some("plan"));

    // P1-R3-01 (Part B): Cold ACP thread with `native_session_id: None, thinking_level: None`
    // — rejected `session/set_mode("auto")` MUST tear down the newly spawned client and MUST NOT
    // persist a temporary `native_session_id` or alter DB config/mode or emit drift events!
    server_enabled
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_enabled_proj_id,
            title: "Cold Empty-Config Agy Thread".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let cold_bare_tid = recv_matching(&server_enabled.handle, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::ThreadCreated { thread: t, .. }
                if t.title == "Cold Empty-Config Agy Thread" =>
            {
                Some(t.id)
            }
            _ => None,
        }
    });
    assert!(!server_enabled.handle.test_has_live_agy_client(&cold_bare_tid));
    assert_eq!(
        server_enabled.handle.test_agy_current_mode(&cold_bare_tid),
        None
    );
    while server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(60))
        .is_some()
    {}

    let bare_reject_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_enabled.clone()),
            thread_id: cold_bare_tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("bare cold ACP thread must reject 'auto'")
    });
    assert_eq!(bare_reject_err.status_code, 400);
    assert_eq!(bare_reject_err.code, "config_update_failed");
    assert!(
        !server_enabled.handle.test_has_live_agy_client(&cold_bare_tid),
        "P1-R3-01: bare cold client must be torn down on reject"
    );
    assert_eq!(
        server_enabled.handle.test_agy_current_mode(&cold_bare_tid),
        None,
        "P1-R3-01: bare cold agy_current_modes must remain None on reject"
    );
    let mut bare_spurious = Vec::new();
    while let Some(seq) = server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(120))
    {
        match &seq.event {
            CoreEvent::ThreadConfigUpdated { thread_id, .. }
            | CoreEvent::SessionModeUpdated { thread_id, .. }
            | CoreEvent::NativeSessionUpdated { thread_id, .. }
                if thread_id == &cold_bare_tid =>
            {
                bare_spurious.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        bare_spurious.is_empty(),
        "P1-R3-01: bare cold rejection must emit ZERO drift events, got: {bare_spurious:?}"
    );
    let bare_meta = db_enabled
        .get_thread_metadata(&cold_bare_tid, unix_epoch_ms())
        .unwrap()
        .expect("bare thread metadata");
    assert_eq!(
        bare_meta.model_id.as_deref(),
        Some("gemini-3-pro"),
        "P1-R3-01: DB model_id must remain untouched on rejected mode switch"
    );
    assert_eq!(bare_meta.thinking_level, None);
    assert_eq!(
        bare_meta.native_session_id, None,
        "P1-R3-01: temporary native_session_id MUST NOT be persisted to SQLite on rejected mode switch"
    );
    assert_eq!(bare_meta.permission_mode, None);

    // P1-R3-01 (Part C): Live ACP thread in `dangerously-skip-permissions` (`skip_permissions=true`)
    // attempts permission-restart switch to `"auto"` (`skip_permissions=false`) which triggers a
    // real client restart and then ACP rejects `session/set_mode("auto")` -> temporary restarted
    // client MUST be torn down and `agy_current_modes` MUST be restored to
    // `Some("dangerously-skip-permissions")` with ZERO DB/event drift!
    let _ = rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_enabled.clone()),
            thread_id: enabled_tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into()),
        })
        .await
        .expect("switch live ACP client to dangerously-skip-permissions")
    });
    assert!(server_enabled.handle.test_has_live_agy_client(&enabled_tid));
    assert_eq!(
        server_enabled
            .handle
            .test_agy_current_mode(&enabled_tid)
            .as_deref(),
        Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    while server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(60))
        .is_some()
    {}

    let restart_reject_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client_enabled, &server_enabled).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_enabled.clone()),
            thread_id: enabled_tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("permission-restart ACP rejection on 'auto' must fail")
    });
    assert_eq!(restart_reject_err.status_code, 400);
    assert_eq!(restart_reject_err.code, "config_update_failed");
    assert!(
        !server_enabled.handle.test_has_live_agy_client(&enabled_tid),
        "P1-R3-01: temporary restarted client must be torn down on reject"
    );
    assert_eq!(
        server_enabled
            .handle
            .test_agy_current_mode(&enabled_tid)
            .as_deref(),
        Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS),
        "P1-R3-01: in-memory agy_current_modes must be restored after permission-restart rejection"
    );
    let mut restart_spurious = Vec::new();
    while let Some(seq) = server_enabled
        .handle
        .recv_event_timeout(Duration::from_millis(120))
    {
        match &seq.event {
            CoreEvent::ThreadConfigUpdated { thread_id, .. }
            | CoreEvent::SessionModeUpdated { thread_id, .. }
            | CoreEvent::NativeSessionUpdated { thread_id, .. }
                if thread_id == &enabled_tid =>
            {
                restart_spurious.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        restart_spurious.is_empty(),
        "P1-R3-01: permission-restart rejection must emit ZERO drift events, got: {restart_spurious:?}"
    );
    let meta_after_restart = db_enabled
        .get_thread_metadata(&enabled_tid, unix_epoch_ms())
        .unwrap()
        .expect("thread metadata after restart reject");
    assert_eq!(meta_after_restart.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_restart.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(
        meta_after_restart.permission_mode.as_deref(),
        Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );

    client_enabled.handle.shutdown_sync();
    server_enabled.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_03_send_and_create_reject_tampered_images_and_files_after_upload_commit() {
    let dir = wo211a_temp_dir("p1-03-tamper");
    let server = spawn_peer_node(&dir, "server", None);
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_, sws_a) = open_shared_workspace(&server, &dir.join("ws-a"), "sws-a");
    let (_, sws_b) = open_shared_workspace(&server, &dir.join("ws-b"), "sws-b");
    set_peer_grant(&server, &client_node.host_id, PeerCapabilities::all());

    let png_bytes = make_test_png(32, 32, [10, 200, 100, 255]);
    let png_sha = sha256_hex(&png_bytes);
    let file_bytes = b"wo211a-original-payload-bytes-0123456789".to_vec();
    let file_sha = sha256_hex(&file_bytes);
    let server_att_dir = attachments_dir_for_db_path(&server.db_path);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let rpc = connect_rpc_client(&client_node, &server).await;

        // Create a valid thread first for `thread_send` checks.
        let base_thread = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_a.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                first_prompt: "base thread".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect("create base thread");

        // 1. Commit real image upload via WO-195.
        let img_begin = rpc
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: sws_a.clone(),
                purpose: RemoteUploadPurpose::Image,
                file_name: "check.png".into(),
                mime_type: Some("image/png".into()),
                total_bytes: png_bytes.len() as u64,
            })
            .await
            .unwrap();
        rpc.upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
            shared_workspace_id: sws_a.clone(),
            upload_id: img_begin.upload_id.clone(),
            offset: 0,
            data_base64: STANDARD.encode(&png_bytes),
        })
        .await
        .unwrap();
        let img_att = rpc
            .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
                shared_workspace_id: sws_a.clone(),
                upload_id: img_begin.upload_id,
                expected_sha256: png_sha,
            })
            .await
            .unwrap()
            .image_attachment
            .unwrap();

        // Spoofed byte_len in descriptor MUST be rejected.
        let mut bad_len_img = img_att.clone();
        bad_len_img.byte_len += 1;
        let len_err = rpc
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_a.clone()),
                thread_id: base_thread.thread_id.clone(),
                message: "spoofed len".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: vec![bad_len_img],
                file_attachments: Vec::new(),
            })
            .await
            .expect_err("spoofed byte_len must fail");
        assert_eq!(len_err.status_code, 422);
        assert_eq!(len_err.code, "integrity_mismatch");

        // Tamper with committed image file on disk (preserving exact byte length!).
        let img_disk_path = server_att_dir.join(&img_att.rel_path);
        let mut tampered_img = std::fs::read(&img_disk_path).unwrap();
        let last_idx = tampered_img.len() - 1;
        tampered_img[last_idx] ^= 0xFF;
        std::fs::write(&img_disk_path, &tampered_img).unwrap();

        let img_send_err = rpc
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_a.clone()),
                thread_id: base_thread.thread_id.clone(),
                message: "tampered img send".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: vec![img_att.clone()],
                file_attachments: Vec::new(),
            })
            .await
            .expect_err("tampered image on disk must be rejected on thread_send");
        assert_eq!(img_send_err.status_code, 422);
        assert_eq!(img_send_err.code, "sha256_mismatch");

        let img_create_err = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_a.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                first_prompt: "tampered img create".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: vec![img_att],
                file_attachments: Vec::new(),
                permission_mode: None,
            })
            .await
            .expect_err("tampered image on disk must be rejected on create_thread");
        assert_eq!(img_create_err.status_code, 422);
        assert_eq!(img_create_err.code, "sha256_mismatch");

        // 2. Commit real general file upload via WO-195 under `sws_a`.
        let file_begin = rpc
            .upload_attachment_begin(&RemoteUploadAttachmentBeginParams {
                shared_workspace_id: sws_a.clone(),
                purpose: RemoteUploadPurpose::File,
                file_name: "audit.txt".into(),
                mime_type: Some("text/plain".into()),
                total_bytes: file_bytes.len() as u64,
            })
            .await
            .unwrap();
        rpc.upload_attachment_chunk(&RemoteUploadAttachmentChunkParams {
            shared_workspace_id: sws_a.clone(),
            upload_id: file_begin.upload_id.clone(),
            offset: 0,
            data_base64: STANDARD.encode(&file_bytes),
        })
        .await
        .unwrap();
        let file_att = rpc
            .upload_attachment_commit(&RemoteUploadAttachmentCommitParams {
                shared_workspace_id: sws_a.clone(),
                upload_id: file_begin.upload_id,
                expected_sha256: file_sha,
            })
            .await
            .unwrap()
            .file_attachment
            .unwrap();

        // Cross-workspace reuse (uploaded to sws_a, referenced on sws_b) MUST be rejected.
        let cross_ws_err = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_b.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                first_prompt: "cross ws replay".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: vec![file_att.clone()],
                permission_mode: None,
            })
            .await
            .expect_err("cross-workspace file receipt replay must be rejected");
        assert_eq!(cross_ws_err.status_code, 403);
        assert_eq!(cross_ws_err.code, "workspace_scope_mismatch");

        // Planted file without upload receipt MUST be rejected.
        let planted_path = server_att_dir
            .join(crate::peer::REMOTE_UPLOADS_SUBDIR)
            .join("planted-no-receipt.txt");
        std::fs::write(&planted_path, b"planted").unwrap();
        let planted_err = rpc
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_a.clone()),
                thread_id: base_thread.thread_id.clone(),
                message: "planted file".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: vec![FilePathAttachment {
                    path: planted_path.to_string_lossy().into_owned(),
                    is_dir: false,
                }],
            })
            .await
            .expect_err("file without upload receipt must be rejected");
        assert_eq!(planted_err.status_code, 403);
        assert_eq!(planted_err.code, "upload_receipt_missing");

        // Tamper with committed file bytes on disk (same length!) -> rejected on send & create.
        let mut tampered_file = std::fs::read(&file_att.path).unwrap();
        tampered_file[0] ^= 0x01;
        std::fs::write(&file_att.path, &tampered_file).unwrap();

        let file_send_err = rpc
            .thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_a.clone()),
                thread_id: base_thread.thread_id.clone(),
                message: "tampered file send".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: vec![file_att.clone()],
            })
            .await
            .expect_err("tampered file on disk must be rejected on thread_send");
        assert_eq!(file_send_err.status_code, 422);
        assert_eq!(file_send_err.code, "sha256_mismatch");

        let file_create_err = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_a.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: None,
                first_prompt: "tampered file create".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: vec![file_att],
                permission_mode: None,
            })
            .await
            .expect_err("tampered file on disk must be rejected on create_thread");
        assert_eq!(file_create_err.status_code, 422);
        assert_eq!(file_create_err.code, "sha256_mismatch");
    });

    client_node.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_04_legacy_host_rejects_explicit_permission_mode_without_running_turn_1() {
    let dir = wo211a_temp_dir("p1-04-legacy-mode");
    let captured_launches = Arc::new(Mutex::new(Vec::<CapturedCodexLaunch>::new()));
    let codex_factory = make_policy_capturing_codex_factory(Arc::clone(&captured_launches));
    let server = spawn_peer_node(&dir, "server", Some(codex_factory));
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws"), "sws-legacy");
    set_peer_grant(&server, &client_node.host_id, PeerCapabilities::all());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let rpc = connect_rpc_client(&client_node, &server).await;

        // 1. Legacy host lacking `remote_permission_mode_v1` + explicit permission_mode ->
        //    MUST fail fast with 501 BEFORE calling `create_thread` / executing Turn 1!
        let err = create_remote_thread_with_fallback(
            &rpc,
            &RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "must never run turn 1 under silent default".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some(CODEX_MODE_FULL_ACCESS.into()),
            },
            Some(true),
            Some(false),
        )
        .await
        .expect_err("legacy host must reject explicit permission_mode before Turn 1");
        assert_eq!(err.status_code, 501);
        assert_eq!(err.code, "create_thread_permission_mode_unsupported");

        // Verify ZERO Codex turns were launched!
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            captured_launches.lock().unwrap().is_empty(),
            "Turn 1 MUST NOT execute when explicit permission_mode is unsupported on legacy host"
        );

        // 2. When user explicitly leaves permission_mode as default (`None`), legacy host succeeds!
        let ok_resp = create_remote_thread_with_fallback(
            &rpc,
            &RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Codex,
                model_id: Some("gpt-5.4".into()),
                thinking_level: Some(ThinkingLevel::High),
                first_prompt: "explicit default mode on legacy host".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: None,
            },
            Some(true),
            Some(false),
        )
        .await
        .expect("default permission_mode=None must succeed on legacy host");
        assert!(!ok_resp.thread_id.is_empty());
    });

    client_node.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p0_02_p1_01_core_submission_id_events_and_failure_correlation() {
    let dir = wo211a_temp_dir("p0-02-p1-01-core");
    let server = spawn_peer_node(&dir, "server", None);
    let client_node = spawn_peer_node(&dir, "client", None);
    mutually_pair(&server, &client_node);

    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws"), "sws-subid");
    set_peer_grant(&server, &client_node.host_id, PeerCapabilities::all());

    // 1. CreateRemoteThread emits `RemoteThreadCreated` with exact `submission_id`.
    client_node
        .handle
        .try_send(UiCommand::CreateRemoteThread {
            host_id: server.host_id.clone(),
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Codex,
            model_id: Some("gpt-5.4".into()),
            thinking_level: None,
            permission_mode: None,
            first_prompt: "submission id create check".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            submission_id: "rcreate-77".into(),
        })
        .unwrap();
    let created_tid = recv_matching(&client_node.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemoteThreadCreated {
            host_id,
            shared_workspace_id,
            thread_id,
            submission_id,
        } if host_id == server.host_id
            && shared_workspace_id == sws_id
            && submission_id == "rcreate-77" =>
        {
            Some(thread_id)
        }
        _ => None,
    });

    // 2. SendRemoteThreadPrompt emits `RemotePromptSubmitted` with exact `submission_id`.
    client_node
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: server.host_id.clone(),
            thread_id: created_tid.clone(),
            shared_workspace_id: Some(sws_id.clone()),
            content: "follow up with sub id".into(),
            references: Vec::new(),
            draft_key: String::new(),
            draft_version: 0,
            submission_id: "rqueue-88".into(),
        })
        .unwrap();
    recv_matching(&client_node.handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::RemotePromptSubmitted {
            host_id,
            thread_id,
            submission_id,
            ..
        } if host_id == server.host_id
            && thread_id == created_tid
            && submission_id == "rqueue-88" =>
        {
            Some(())
        }
        _ => None,
    });

    // 3. Failing SendRemoteThreadPrompt emits `RemotePromptFailed` carrying exact `submission_id`.
    client_node
        .handle
        .try_send(UiCommand::SendRemoteThreadPrompt {
            host_id: "unknown-offline-host".into(),
            thread_id: created_tid,
            shared_workspace_id: Some(sws_id.clone()),
            content: "should fail with exact sub id".into(),
            references: Vec::new(),
            draft_key: String::new(),
            draft_version: 0,
            submission_id: "rqueue-fail-99".into(),
        })
        .unwrap();
    recv_matching(&client_node.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemotePromptFailed {
            submission_id,
            is_transport_error,
            ..
        } if submission_id == "rqueue-fail-99" && is_transport_error => Some(()),
        _ => None,
    });

    // 4. Failing CreateRemoteThread emits `RemoteThreadCreateFailed` carrying exact `submission_id`.
    client_node
        .handle
        .try_send(UiCommand::CreateRemoteThread {
            host_id: "unknown-offline-host".into(),
            shared_workspace_id: sws_id,
            harness: HarnessKind::Codex,
            model_id: None,
            thinking_level: None,
            permission_mode: None,
            first_prompt: "should fail create".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            images: Vec::new(),
            files: Vec::new(),
            submission_id: "rcreate-fail-100".into(),
        })
        .unwrap();
    recv_matching(&client_node.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::RemoteThreadCreateFailed {
            submission_id,
            is_transport_error,
            ..
        } if submission_id == "rcreate-fail-100" && is_transport_error => Some(()),
        _ => None,
    });

    client_node.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Debug, Default)]
struct R4AcpMockLog {
    created_sessions: Vec<String>,
    set_modes: Vec<(String, String)>,
    set_config_options: Vec<(String, String, String)>,
    current_model_by_session: std::collections::HashMap<String, String>,
    current_thought_by_session: std::collections::HashMap<String, String>,
    closed_sessions: Vec<String>,
    server_request_replies: Vec<(i64, serde_json::Value)>,
}

fn make_r4_acp_factory(
    log: Arc<Mutex<R4AcpMockLog>>,
    rejected_modes: Arc<Mutex<std::collections::HashSet<String>>>,
    emit_load_bidir_requests: bool,
) -> AgyClientFactory {
    let session_seq = Arc::new(AtomicU64::new(1));
    let msg_seq = Arc::new(AtomicU64::new(1));
    Arc::new(move |req: &AgySessionLaunchRequest| {
        let log = Arc::clone(&log);
        let rej_modes = Arc::clone(&rejected_modes);
        let sess_seq = Arc::clone(&session_seq);
        let m_seq = Arc::clone(&msg_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r4 agy c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r4 agy s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let mut current_model = "gemini-3-pro".to_string();
            let mut current_thought = "medium".to_string();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let make_config_options = |model: &str, thought: &str| {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": model,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                            { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": thought,
                        "options": [
                            { "value": "low", "name": "Low" },
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                // Capture client replies to mock server-initiated requests (id without method).
                if msg.get("method").is_none()
                    && let Some(reply_id) = msg.get("id").and_then(|v| v.as_i64())
                {
                    log.lock()
                        .unwrap()
                        .server_request_replies
                        .push((reply_id, msg.clone()));
                    line.clear();
                    continue;
                }
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r4-mock-agy", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = sess_seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r4-sess-{n}");
                        {
                            let mut guard = log.lock().unwrap();
                            guard.created_sessions.push(active_sid.clone());
                            guard
                                .current_model_by_session
                                .insert(active_sid.clone(), current_model.clone());
                            guard
                                .current_thought_by_session
                                .insert(active_sid.clone(), current_thought.clone());
                        }
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": current_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" },
                                            { "id": "auto", "name": "Auto" }
                                        ]
                                    },
                                    "configOptions": make_config_options(&current_model, &current_thought)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        active_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r4-loaded")
                            .to_string();
                        {
                            let mut guard = log.lock().unwrap();
                            guard
                                .current_model_by_session
                                .insert(active_sid.clone(), current_model.clone());
                            guard
                                .current_thought_by_session
                                .insert(active_sid.clone(), current_thought.clone());
                        }
                        if emit_load_bidir_requests {
                            // Emit real bidirectional requests + unsupported server request
                            // BEFORE returning the `session/load` JSON-RPC response!
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 701,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": active_sid,
                                        "toolCall": {
                                            "toolCallId": "call-r4-701",
                                            "name": "run_command",
                                            "kind": "execute",
                                            "args": { "CommandLine": "echo r4-perm" }
                                        },
                                        "options": [
                                            { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                        ]
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 702,
                                    "method": "elicitation/create",
                                    "params": {
                                        "sessionId": active_sid,
                                        "mode": "form",
                                        "message": "R4 Elicitation Prompt",
                                        "requestedSchema": {
                                            "type": "object",
                                            "title": "R4Choice",
                                            "properties": {
                                                "branch": { "type": "string", "title": "Branch" }
                                            }
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 703,
                                    "method": "vendor/unsupported_bidir",
                                    "params": { "sessionId": active_sid }
                                }),
                            );
                        }
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "models": {
                                        "currentModelId": current_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" },
                                            { "id": "auto", "name": "Auto" }
                                        ]
                                    },
                                    "configOptions": make_config_options(&current_model, &current_thought)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let config_id = params["configId"].as_str().unwrap_or("").to_string();
                        let value = params["value"].as_str().unwrap_or("").to_string();
                        if config_id == "model" && !value.is_empty() {
                            current_model = value.clone();
                        }
                        if config_id == "thought_level" && !value.is_empty() {
                            current_thought = value.clone();
                        }
                        {
                            let mut guard = log.lock().unwrap();
                            guard
                                .set_config_options
                                .push((sid.clone(), config_id, value));
                            guard
                                .current_model_by_session
                                .insert(sid.clone(), current_model.clone());
                            guard
                                .current_thought_by_session
                                .insert(sid, current_thought.clone());
                        }
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id_val,
                                    "result": {
                                        "configOptions": make_config_options(&current_model, &current_thought)
                                    }
                                }),
                            );
                        }
                    }
                    "session/set_mode" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mode_id = params["modeId"].as_str().unwrap_or("").to_string();
                        let should_reject = rej_modes.lock().unwrap().contains(&mode_id);
                        log.lock().unwrap().set_modes.push((sid, mode_id.clone()));
                        if let Some(id_val) = id {
                            if should_reject {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id_val,
                                        "error": {
                                            "code": -32001,
                                            "message": format!("mock ACP rejected mode '{mode_id}'")
                                        }
                                    }),
                                );
                            } else {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                            }
                        }
                    }
                    "session/close" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        log.lock().unwrap().closed_sessions.push(sid);
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                    "session/prompt" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mid = format!("agy-r4-msg-{}", m_seq.fetch_add(1, Ordering::SeqCst));
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "agent_message_chunk",
                                        "messageId": mid,
                                        "content": { "type": "text", "text": "agy r4 ok" }
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn", "messageId": mid }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    })
}

fn query_journal_event_types(db: &WorkbenchDb, thread_id: &str) -> Vec<String> {
    let mut stmt = db
        .conn()
        .prepare("SELECT event_type FROM event_journal WHERE thread_id = ?1 ORDER BY rowid ASC")
        .expect("prepare journal query");
    stmt.query_map([thread_id], |row| row.get::<_, String>(0))
        .expect("query journal")
        .map(|r| r.unwrap())
        .collect()
}

fn query_native_epoch(db: &WorkbenchDb, thread_id: &str) -> i64 {
    db.conn()
        .query_row(
            "SELECT native_epoch FROM thread_context_states WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .unwrap_or(0)
}

#[test]
fn wo211a_p1_r4_01_acp_cold_resume_replays_deferred_interactions_and_cancels_on_reject() {
    let dir = wo211a_temp_dir("p1-r4-01-deferred-events");
    let log = Arc::new(Mutex::new(R4AcpMockLog::default()));
    let rejected_modes = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    rejected_modes.lock().unwrap().insert("auto".to_string());
    let agy_factory = make_r4_acp_factory(Arc::clone(&log), Arc::clone(&rejected_modes), true);

    let server = spawn_peer_node_with_factories(&dir, "srv-r4-01", None, Some(agy_factory));
    let client = spawn_peer_node(&dir, "cli-r4-01", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r4-01"), "sws-r4-01");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Create thread + run turn 1 so it has a bound `native_session_id`.
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed native session".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create agy thread");
        created.thread_id
    });
    // Wait for Turn 1 completion, then tear down live client so next mode switch cold-resumes via `session/load`.
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    log.lock().unwrap().server_request_replies.clear();

    // Part A: Cold-resume `session/load` emits PermissionRequested(701) + ElicitationRequested(702)
    // + unsupported bidir(703), then `session/set_mode("auto")` is REJECTED!
    // MUST cancel pending server requests (701 & 702), tear down temporary client, and leak ZERO
    // interactions / catalog / mode events / server_request.rejected journal entries!
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let journal_before_reject = query_journal_event_types(&db, &tid);

    let reject_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("rejected cold-resume mode switch must fail")
    });
    assert_eq!(reject_err.status_code, 400);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    assert_eq!(
        server.handle.test_agy_pending_interaction_count(&tid),
        0,
        "P1-R4-01: rejected cold-resume must not register pending interactions"
    );
    // Allow mock reader thread a tiny moment to observe cancel replies written before shutdown.
    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cancel_deadline {
        let replies = log.lock().unwrap().server_request_replies.clone();
        if replies.iter().any(|(id, _)| *id == 701) && replies.iter().any(|(id, _)| *id == 702) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    {
        let replies = log.lock().unwrap().server_request_replies.clone();
        assert!(
            replies.iter().any(|(id, _)| *id == 701),
            "P1-R4-01: failed temporary client must cancel pending PermissionRequested(701): {replies:?}"
        );
        assert!(
            replies.iter().any(|(id, _)| *id == 702),
            "P1-R4-01: failed temporary client must cancel pending ElicitationRequested(702): {replies:?}"
        );
    }
    let mut leaked_events = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(100)) {
        match &seq.event {
            CoreEvent::InteractionRequested { .. }
            | CoreEvent::AgyModesLoaded { .. }
            | CoreEvent::ModelsLoaded { .. }
            | CoreEvent::SessionModeUpdated { .. }
            | CoreEvent::NativeSessionUpdated { .. } => {
                leaked_events.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        leaked_events.is_empty(),
        "P1-R4-01: rejected cold-resume must emit ZERO interaction/catalog/mode/session events: {leaked_events:?}"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid),
        journal_before_reject,
        "P1-R4-01: rejected cold-resume must leave journal untouched"
    );

    // Part B: Now cold-resume with VALID `session/set_mode("plan")`!
    // MUST replay preserved PermissionRequested(701) -> ElicitationRequested(702) ->
    // ServerRequestRejected(703) in exact original arrival order, PLUS emit AgyModesLoaded & ModelsLoaded!
    let ok_resp = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("valid cold-resume mode switch must succeed")
    });
    assert_eq!(ok_resp.permission_mode.as_deref(), Some("plan"));

    let mut saw_models = false;
    let mut saw_modes = false;
    let mut saw_mode_updated = false;
    let mut interaction_kinds: Vec<&'static str> = Vec::new();
    let collect_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < collect_deadline && (interaction_kinds.len() < 2 || !saw_models || !saw_modes || !saw_mode_updated) {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::ModelsLoaded { harness: HarnessKind::Agy, .. } => saw_models = true,
                CoreEvent::AgyModesLoaded { .. } => saw_modes = true,
                CoreEvent::SessionModeUpdated { thread_id, mode_id }
                    if thread_id == tid && mode_id == "plan" =>
                {
                    saw_mode_updated = true;
                }
                CoreEvent::InteractionRequested { updated_thread, item }
                    if updated_thread.id == tid =>
                {
                    if let TranscriptItem::Interaction { card, .. } = item.item {
                        match card.payload {
                            crate::model::InteractionPayload::Approval(_) => {
                                interaction_kinds.push("permission");
                            }
                            crate::model::InteractionPayload::Question(_) => {
                                interaction_kinds.push("elicitation");
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    assert!(saw_models, "P1-R4-01: deferred ModelsLoaded catalog must be emitted on success");
    assert!(saw_modes, "P1-R4-01: deferred AgyModesLoaded must be emitted on success");
    assert!(saw_mode_updated, "P1-R4-01: SessionModeUpdated('plan') must be emitted on success");
    assert_eq!(
        interaction_kinds,
        vec!["permission", "elicitation"],
        "P1-R4-01: PermissionRequested and ElicitationRequested from session/load must be replayed in exact arrival order"
    );
    assert_eq!(
        server.handle.test_agy_pending_interaction_count(&tid),
        2,
        "P1-R4-01: both replayed bidirectional interactions must be registered in pending_agy_interactions"
    );
    let journal_after_ok = query_journal_event_types(&db, &tid);
    assert!(
        journal_after_ok
            .iter()
            .any(|t| t == "agy.server_request.rejected"),
        "P1-R4-01: deferred ServerRequestRejected must be processed on success: {journal_after_ok:?}"
    );
    assert!(
        journal_after_ok.iter().any(|t| t == "agy.session.bound"),
        "P1-R4-01: deferred agy.session.bound journal must be written on success: {journal_after_ok:?}"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r4_02_acp_mode_probe_defers_family_reset_permission_restart_and_pending_mode_restore()
{
    let dir = wo211a_temp_dir("p1-r4-02-defer-all-side-effects");
    let log = Arc::new(Mutex::new(R4AcpMockLog::default()));
    let rejected_modes = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    rejected_modes.lock().unwrap().insert("auto".to_string());
    let agy_factory = make_r4_acp_factory(Arc::clone(&log), Arc::clone(&rejected_modes), false);

    let server = spawn_peer_node_with_factories(&dir, "srv-r4-02", None, Some(agy_factory));
    let client = spawn_peer_node(&dir, "cli-r4-02", None);
    mutually_pair(&server, &client);
    let (ws_proj_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r4-02"), "sws-r4-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Seed a Gemini Agy thread with a live bound native_session_id `S0`.
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed gemini session".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect("create gemini thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let orig_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .expect("thread meta");
    let orig_sid = orig_meta
        .native_session_id
        .clone()
        .expect("bound native_session_id S0");
    let orig_epoch = query_native_epoch(&db, &tid);
    let orig_journal = query_journal_event_types(&db, &tid);

    // (A) HOT cross-family switch (live Gemini S0 -> Claude + rejected "auto"):
    //     MUST NOT reset native_session_id, advance native_epoch, write model_family_reset
    //     journal, consume agy_pending_mode_restore, or emit NativeSessionUpdated!
    assert!(server.handle.test_has_live_agy_client(&tid));
    server
        .handle
        .test_set_agy_pending_mode_restore(&tid, Some("plan".into()));
    let hot_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("hot cross-family rejected mode must fail")
    });
    assert_eq!(hot_err.status_code, 400);
    let meta_after_hot = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_after_hot.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R4-02(hot): native_session_id must NOT be cleared on reject"
    );
    assert_eq!(meta_after_hot.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_hot.permission_mode.as_deref(), Some("plan"));
    assert_eq!(
        query_native_epoch(&db, &tid),
        orig_epoch,
        "P1-R4-02(hot): native_epoch must NOT advance on reject"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid),
        orig_journal,
        "P1-R4-02(hot): event_journal must have ZERO drift on reject"
    );
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("plan"),
        "P1-R4-02(hot): agy_pending_mode_restore must NOT be consumed on reject"
    );
    let mut drift_hot = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
        match &seq.event {
            CoreEvent::NativeSessionUpdated { thread_id, .. }
            | CoreEvent::ThreadConfigUpdated { thread_id, .. }
            | CoreEvent::SessionModeUpdated { thread_id, .. }
                if thread_id == &tid =>
            {
                drift_hot.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        drift_hot.is_empty(),
        "P1-R4-02(hot): ZERO drift events allowed on reject: {drift_hot:?}"
    );

    // (B) COLD cross-family switch (no live client, DB still bound to Gemini S0 -> Claude + rejected "auto"):
    //     MUST NOT reset native_session_id, advance native_epoch, write journal, or emit events!
    assert!(!server.handle.test_has_live_agy_client(&tid));
    let cold_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("cold cross-family rejected mode must fail")
    });
    assert_eq!(cold_err.status_code, 400);
    let meta_after_cold = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_after_cold.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R4-02(cold): native_session_id must NOT be cleared on reject"
    );
    assert_eq!(
        query_native_epoch(&db, &tid),
        orig_epoch,
        "P1-R4-02(cold): native_epoch must NOT advance on reject"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid),
        orig_journal,
        "P1-R4-02(cold): event_journal must have ZERO drift on reject"
    );
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("plan"),
        "P1-R4-02(cold): agy_pending_mode_restore must NOT be consumed on reject"
    );
    let mut drift_cold = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
        match &seq.event {
            CoreEvent::NativeSessionUpdated { thread_id, .. }
            | CoreEvent::ThreadConfigUpdated { thread_id, .. }
            | CoreEvent::SessionModeUpdated { thread_id, .. }
                if thread_id == &tid =>
            {
                drift_cold.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        drift_cold.is_empty(),
        "P1-R4-02(cold): ZERO drift events allowed on reject: {drift_cold:?}"
    );

    // (C) HOT permission-restart (live client in dangerously-skip-permissions -> rejected "auto"):
    //     MUST NOT append `agy.session.permission_restart` journal before `session/set_mode` succeeds!
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into()),
        })
        .await
        .expect("switch into skip-permissions must succeed");
    });
    assert!(server.handle.test_has_live_agy_client(&tid));
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let journal_before_perm_restart = query_journal_event_types(&db, &tid);
    let epoch_before_perm_restart = query_native_epoch(&db, &tid);

    let perm_restart_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("permission-restart rejected mode must fail")
    });
    assert_eq!(perm_restart_err.status_code, 400);
    assert_eq!(
        query_journal_event_types(&db, &tid),
        journal_before_perm_restart,
        "P1-R4-02(perm-restart): must NOT write agy.session.permission_restart journal on reject"
    );
    assert_eq!(
        query_native_epoch(&db, &tid),
        epoch_before_perm_restart
    );

    // (D) Bare cold thread (`permission_mode = None`) with seeded `agy_pending_mode_restore = Some("plan")`:
    //     rejected `session/set_mode("auto")` MUST NOT consume `agy_pending_mode_restore`, MUST NOT
    //     call `session/set_mode("plan")`, and MUST NOT emit `SessionModeUpdated`!
    server
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_proj_id,
            title: "R4 Pending Restore Thread".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let bare_tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R4 Pending Restore Thread" => {
            Some(t.id)
        }
        _ => None,
    });
    server
        .handle
        .test_set_agy_pending_mode_restore(&bare_tid, Some("plan".into()));
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let set_modes_before_bare = log.lock().unwrap().set_modes.len();

    let bare_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: bare_tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("bare thread with pending_mode_restore must reject 'auto'")
    });
    assert_eq!(bare_err.status_code, 400);
    assert_eq!(
        server
            .handle
            .test_agy_pending_mode_restore(&bare_tid)
            .as_deref(),
        Some("plan"),
        "P1-R4-02(pending-restore): agy_pending_mode_restore MUST NOT be consumed on reject"
    );
    let new_set_modes = log.lock().unwrap().set_modes[set_modes_before_bare..].to_vec();
    assert!(
        !new_set_modes.iter().any(|(_, m)| m == "plan"),
        "P1-R4-02(pending-restore): must NOT send premature session/set_mode('plan') during probe: {new_set_modes:?}"
    );
    let mut bare_drift = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
        if let CoreEvent::SessionModeUpdated { thread_id, .. }
        | CoreEvent::NativeSessionUpdated { thread_id, .. } = &seq.event
            && thread_id == &bare_tid
        {
            bare_drift.push(format!("{:?}", seq.event));
        }
    }
    assert!(
        bare_drift.is_empty(),
        "P1-R4-02(pending-restore): ZERO mode/session events on reject: {bare_drift:?}"
    );

    // (E) Now run a SUCCEEDING cold cross-family switch on `tid` (Gemini S0 -> Claude + "plan"):
    //     deferred model_family_reset MUST now commit (epoch advances by +1, journal records
    //     `agy.session.model_family_reset` & `agy.session.bound`, native_session_id switches to new sid)!
    let ok_cross = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("succeeding cross-family switch must commit")
    });
    assert_eq!(ok_cross.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(ok_cross.permission_mode.as_deref(), Some("plan"));
    assert_eq!(
        query_native_epoch(&db, &tid),
        epoch_before_perm_restart + 1,
        "P1-R4-02(commit): succeeding cross-family switch must advance native_epoch by 1"
    );
    let final_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_ne!(
        final_meta.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R4-02(commit): succeeding cross-family switch must bind the new Claude session"
    );
    let committed_sid = final_meta
        .native_session_id
        .clone()
        .expect("committed Claude session id");
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R9: multi-step model+thinking commit must gracefully recycle the idle ACP client"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan")
    );
    {
        let log_guard = log.lock().unwrap();
        assert!(
            log_guard.created_sessions.contains(&committed_sid),
            "P1-R4-02(commit): bound native_session_id must be a created session: {committed_sid}"
        );
        assert!(
            !log_guard.closed_sessions.contains(&committed_sid),
            "P1-R4-02(commit): graceful recycle must never call session/close on bound session"
        );
        assert!(
            log_guard.set_config_options.iter().any(|(s, cfg, val)| {
                s == &committed_sid && cfg == "model" && val == "claude-sonnet-4-5"
            }),
            "P1-R5-01: ACP must receive real session/set_config_option(model, claude-sonnet-4-5): {:?}",
            log_guard.set_config_options
        );
        assert_eq!(
            log_guard
                .current_model_by_session
                .get(&committed_sid)
                .map(String::as_str),
            Some("claude-sonnet-4-5"),
            "P1-R5-01: mock ACP actual currentModelId must match committed DB/RPC model"
        );
    }
    let final_journal = query_journal_event_types(&db, &tid);
    assert!(
        final_journal
            .iter()
            .any(|t| t == "agy.session.model_family_reset"),
        "P1-R4-02(commit): agy.session.model_family_reset must be logged after commit: {final_journal:?}"
    );
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid),
        None,
        "P1-R4-02(commit): agy_pending_mode_restore must be cleared after commit"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r4_03_cross_family_combined_update_never_rebinds_closed_old_family_session() {
    let dir = wo211a_temp_dir("p1-r4-03-cross-family-rebind");
    let log = Arc::new(Mutex::new(R4AcpMockLog::default()));
    let rejected_modes = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    let agy_factory = make_r4_acp_factory(Arc::clone(&log), Arc::clone(&rejected_modes), false);

    let server = spawn_peer_node_with_factories(&dir, "srv-r4-03", None, Some(agy_factory));
    let client = spawn_peer_node(&dir, "cli-r4-03", None);
    mutually_pair(&server, &client);
    let (ws_proj_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r4-03"), "sws-r4-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    // Create a Gemini Agy thread with `native_session_id: None` and no live client.
    server
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_proj_id,
            title: "R4 Unbound Gemini Thread".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: None,
            native_session_id: None,
        })
        .unwrap();
    let tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R4 Unbound Gemini Thread" => {
            Some(t.id)
        }
        _ => None,
    });
    assert!(!server.handle.test_has_live_agy_client(&tid));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Send combined cross-family `{ model_id: "claude-sonnet-4-5", permission_mode: "plan" }`!
    let resp = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("combined cross-family update must succeed")
    });
    assert_eq!(resp.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(resp.permission_mode.as_deref(), Some("plan"));

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .expect("thread meta");
    let bound_sid = meta
        .native_session_id
        .clone()
        .expect("P1-R4-03: DB native_session_id must be bound to the created Claude-family session");
    // P1-R9: Multi-step (`model` + `thought_level`) update gracefully recycles the idle ACP
    // subprocess after commit WITHOUT sending `session/close` and while preserving SQLite
    // `native_session_id`, committed config/mode, and in-memory catalog snapshots.
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R9: idle ACP client must be gracefully recycled after multi-step model+thinking commit"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan"),
        "P1-R9: committed in-memory agy_current_modes must be preserved after recycle"
    );
    let cached_opts = server
        .handle
        .test_agy_config_options(&tid)
        .expect("P1-R9: committed in-memory agy_config_options must be preserved after recycle");
    assert_eq!(
        cached_opts
            .iter()
            .find(|o| o.id == "model")
            .map(|o| o.current_value.as_str()),
        Some("claude-sonnet-4-5")
    );
    assert_eq!(
        cached_opts
            .iter()
            .find(|o| o.id == "thought_level")
            .map(|o| o.current_value.as_str()),
        Some("high")
    );
    assert_eq!(
        meta.model_id.as_deref(),
        Some("claude-sonnet-4-5"),
        "P1-R5-01: DB model_id must match confirmed ACP model"
    );
    assert_eq!(
        meta.thinking_level,
        Some(ThinkingLevel::High),
        "P1-R5-01: DB thinking_level must match confirmed ACP thinking level"
    );
    {
        let log_guard = log.lock().unwrap();
        assert_eq!(
            log_guard.created_sessions,
            vec![bound_sid.clone()],
            "P1-R4-03: launching directly in target model family must create ONLY the final bound session"
        );
        assert!(
            log_guard.set_config_options.iter().any(|(s, cfg, val)| {
                s == &bound_sid && cfg == "model" && val == "claude-sonnet-4-5"
            }),
            "P1-R5-01: ACP must receive real session/set_config_option(model, claude-sonnet-4-5): {:?}",
            log_guard.set_config_options
        );
        assert!(
            log_guard.set_config_options.iter().any(|(s, cfg, val)| {
                s == &bound_sid && cfg == "thought_level" && val == "high"
            }),
            "P1-R5-01: ACP must receive real session/set_config_option(thought_level, high): {:?}",
            log_guard.set_config_options
        );
        assert_eq!(
            log_guard
                .current_model_by_session
                .get(&bound_sid)
                .map(String::as_str),
            Some("claude-sonnet-4-5"),
            "P1-R5-01: mock ACP actual currentModelId must strictly match DB/RPC return"
        );
        assert_eq!(
            log_guard
                .current_thought_by_session
                .get(&bound_sid)
                .map(String::as_str),
            Some("high"),
            "P1-R5-01: mock ACP actual thought_level must strictly match DB/RPC return"
        );
    }
    let closed_sessions = log.lock().unwrap().closed_sessions.clone();
    assert!(
        !closed_sessions.contains(&bound_sid),
        "P1-R4-03: DB MUST NEVER be bound to an already-closed session id: closed={closed_sessions:?}, bound={bound_sid}"
    );
    assert!(
        closed_sessions.is_empty(),
        "P1-R4-03: launching directly in target model family & graceful recycle must never call session/close: {closed_sessions:?}"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p2_r4_01_pi_image_encode_failure_settles_staged_receipt() {
    let dir = wo211a_temp_dir("p2-r4-01-pi-staged-receipt");
    let ws_dir = dir.join("ws-pi");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("pi-r4-01.sqlite");

    // Seed workspace, Pi thread, active pinned fact (so `prepare_final_wire_payload_and_stage_receipt`
    // genuinely stages a `fact_delivery_receipts` row!), and a valid image attachment on disk so
    // `dispatch.rs` preflight passes, then tamper the file during Pi mock `get_state` (TOCTOU right
    // before `prepare_final_wire_payload_and_stage_receipt` -> `encode_validated_images_base64`).
    let (ws_id, tid, tampered_img, img_disk_path) = {
        let mut db = WorkbenchDb::open(&db_path).expect("open pi db");
        let now = unix_epoch_ms();
        let ws = db
            .open_or_create_project(&ws_dir.to_string_lossy(), now)
            .expect("open project");
        let thr = db
            .create_thread(
                &ws.id,
                "Pi Staged Receipt Thread",
                HarnessKind::Pi,
                Some("openai/gpt-5.3-codex"),
                Some(ThinkingLevel::Medium),
                None,
                now,
            )
            .expect("create pi thread");
        let _fact = db
            .add_pinned_fact(
                crate::context::FactScopeKind::Project,
                None,
                Some(&ws.id),
                crate::context::FactKind::TaskConstraint,
                "Pinned fact ensuring staged delivery receipt",
                None,
                None,
                now,
            )
            .expect("add pinned context fact");
        let png = make_test_png(8, 8, [10, 20, 30, 255]);
        let att_dir = attachments_dir_for_db_path(&db_path);
        let img = ingest_image_bytes(&att_dir, &png, Some("image/png"), Some("tampered.png"), now)
            .expect("ingest png");
        let disk_path = att_dir.join(&img.rel_path);
        (ws.id, thr.id, img, disk_path)
    };

    // Mock Pi factory with a vision-capable model (`openai/gpt-5.3-codex`).
    // Corrupts `img_disk_path` on `get_state` so `dispatch.rs` preflight succeeds and the failure
    // hits `encode_validated_images_base64` AFTER `prepare_final_wire_payload_and_stage_receipt`!
    let pi_factory: PiClientFactory = Arc::new(move |_req: &PiSessionLaunchRequest| {
        let tamper_path = img_disk_path.clone();
        let (c2s_read, c2s_write) = std::io::pipe().expect("pi c2s pipe");
        let (s2c_read, mut s2c_write) = std::io::pipe().expect("pi s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                    line.clear();
                    continue;
                };
                let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
                let cmd = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if cmd == "get_state" {
                    let _ = std::fs::write(&tamper_path, b"corrupted-bytes-not-matching-sha");
                }
                let resp = match cmd {
                    "get_state" => json!({
                        "type": "response",
                        "id": id,
                        "command": "get_state",
                        "success": true,
                        "data": {
                            "sessionId": "pi-r4-sess-1",
                            "model": { "provider": "openai", "id": "gpt-5.3-codex" },
                            "thinkingLevel": "medium",
                            "isStreaming": false
                        }
                    }),
                    "get_available_models" => json!({
                        "type": "response",
                        "id": id,
                        "command": "get_available_models",
                        "success": true,
                        "data": {
                            "models": [
                                {
                                    "provider": "openai",
                                    "id": "gpt-5.3-codex",
                                    "name": "GPT 5.3 Codex",
                                    "reasoning": true,
                                    "input": ["text", "image"]
                                }
                            ]
                        }
                    }),
                    "get_commands" => json!({
                        "type": "response",
                        "id": id,
                        "command": "get_commands",
                        "success": true,
                        "data": { "commands": [] }
                    }),
                    _ => json!({
                        "type": "response",
                        "id": id,
                        "command": cmd,
                        "success": true,
                        "data": {}
                    }),
                };
                let _ = writeln!(s2c_write, "{resp}");
                let _ = s2c_write.flush();
                line.clear();
            }
        });
        Ok(PiClient::from_io(s2c_read, c2s_write))
    });

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories(
        db_path.clone(),
        cfg,
        None,
        Some(pi_factory),
        None,
    );

    handle
        .try_send(UiCommand::SubmitMediaPrompt {
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "analyze tampered image".into(),
            harness: HarnessKind::Pi,
            model_id: Some("openai/gpt-5.3-codex".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::User {
                draft_key: tid.clone(),
                draft_version: 1,
            },
            references: Vec::new(),
            annotations: Vec::new(),
            images: vec![tampered_img],
        })
        .unwrap();

    let err_msg = recv_matching(&handle, Duration::from_secs(8), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "PiSubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        !err_msg.is_empty(),
        "expected PiSubmitPrompt error on tampered image"
    );

    handle.shutdown_sync();

    let db = WorkbenchDb::open(&db_path).expect("reopen pi db");
    let total_receipts: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fact_delivery_receipts WHERE thread_id = ?1",
            [&tid],
            |r| r.get(0),
        )
        .unwrap();
    let staged_receipts: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fact_delivery_receipts WHERE thread_id = ?1 AND state = 'staged'",
            [&tid],
            |r| r.get(0),
        )
        .unwrap();
    let failed_receipts: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM fact_delivery_receipts WHERE thread_id = ?1 AND state = 'failed'",
            [&tid],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        total_receipts >= 1,
        "P2-R4-01: precondition failed — expected at least 1 staged fact_delivery_receipt row"
    );
    assert_eq!(
        staged_receipts, 0,
        "P2-R4-01: zero unsettled 'staged' receipts may remain in SQLite when Pi image encoding fails"
    );
    assert!(
        failed_receipts >= 1,
        "P2-R4-01: staged receipt must be explicitly settled to 'failed' before returning error"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Debug, Clone, Copy)]
enum R5ModelSwitchMockBehavior {
    /// Returns `currentModelId: "gemini-3-pro"` with empty `configOptions`, and returns `{}`
    /// (unconfirmed) on `session/set_config_option`.
    EmptyCatalogUnconfirmed,
    /// Exposes real `model` `configOptions` (`gemini-3-pro`, `claude-sonnet-4-5`), receives
    /// `session/set_config_option`, and refuses to change `currentValue` (stays `"gemini-3-pro"`).
    RefusesModelSwitchStaysGemini,
    /// `session/load` omits BOTH `models` and `configOptions` (pure empty-catalog cold resume).
    ColdLoadEmptyCatalogNoCurrentModel,
    /// `session/load` reports `currentModelId: "gemini-3-pro"` with empty `configOptions` and
    /// rejects `session/set_config_option`.
    ColdLoadConflictingModelNoConfigOptions,
}

fn make_r5_model_failure_acp_factory(
    behavior: R5ModelSwitchMockBehavior,
    recorded_set_config: Arc<Mutex<Vec<(String, String, String)>>>,
) -> AgyClientFactory {
    let session_seq = Arc::new(AtomicU64::new(1));
    Arc::new(move |req: &AgySessionLaunchRequest| {
        let recorded = Arc::clone(&recorded_set_config);
        let sess_seq = Arc::clone(&session_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r5-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r5-01 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let stuck_config_options = || {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "gemini-3-pro",
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r5-01-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = sess_seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r5-01-sess-{n}");
                        let mut result = json!({
                            "sessionId": active_sid,
                            "models": {
                                "currentModelId": "gemini-3-pro",
                                "availableModels": [
                                    { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                    { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                ]
                            },
                            "modes": {
                                "currentModeId": "default",
                                "availableModes": [
                                    { "id": "default", "name": "Default" },
                                    { "id": "plan", "name": "Plan" }
                                ]
                            }
                        });
                        if matches!(
                            behavior,
                            R5ModelSwitchMockBehavior::RefusesModelSwitchStaysGemini
                        ) {
                            result["configOptions"] = stuck_config_options();
                        }
                        send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": result }));
                    }
                    "session/load" => {
                        active_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r5-01-loaded")
                            .to_string();
                        let result = match behavior {
                            R5ModelSwitchMockBehavior::ColdLoadEmptyCatalogNoCurrentModel => {
                                json!({
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    }
                                })
                            }
                            R5ModelSwitchMockBehavior::ColdLoadConflictingModelNoConfigOptions => {
                                json!({
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    }
                                })
                            }
                            _ => json!({
                                "models": {
                                    "currentModelId": "gemini-3-pro",
                                    "availableModels": [
                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                        { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                    ]
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                }
                            }),
                        };
                        send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": result }));
                    }
                    "session/set_config_option" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let cfg = params["configId"].as_str().unwrap_or("").to_string();
                        let val = params["value"].as_str().unwrap_or("").to_string();
                        recorded.lock().unwrap().push((sid, cfg, val));
                        if let Some(id_val) = id {
                            match behavior {
                                R5ModelSwitchMockBehavior::RefusesModelSwitchStaysGemini => {
                                    send(
                                        &mut w,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "result": { "configOptions": stuck_config_options() }
                                        }),
                                    );
                                }
                                R5ModelSwitchMockBehavior::ColdLoadConflictingModelNoConfigOptions => {
                                    send(
                                        &mut w,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id_val,
                                            "error": { "code": -32601, "message": "method not supported" }
                                        }),
                                    );
                                }
                                _ => {
                                    send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                                }
                            }
                        }
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    })
}

#[test]
fn wo211a_p1_r5_01_combined_update_fails_when_acp_cannot_switch_to_requested_model() {
    let dir = wo211a_temp_dir("p1-r5-01-model-switch-fail");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Part A: `session/new` returns `currentModelId: "gemini-3-pro"` with empty `configOptions`
    // and returns `{}` (unconfirmed) on `session/set_config_option` -> MUST FAIL explicitly!
    {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = make_r5_model_failure_acp_factory(
            R5ModelSwitchMockBehavior::EmptyCatalogUnconfirmed,
            Arc::clone(&recorded),
        );
        let server = spawn_peer_node_with_factories(&dir, "srv-r5-01a", None, Some(factory));
        let client = spawn_peer_node(&dir, "cli-r5-01a", None);
        mutually_pair(&server, &client);
        let (ws_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r5-01a"), "sws-r5-01a");
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        server
            .handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id,
                title: "R5-01A Unbound Gemini".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: None,
                native_session_id: None,
            })
            .unwrap();
        let tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R5-01A Unbound Gemini" => {
                Some(t.id)
            }
            _ => None,
        });
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("claude-sonnet-4-5".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("unconfirmed ACP model switch must fail explicitly")
        });
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "config_update_failed");
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P1-R5-01A: temporary ACP client must be torn down when model switch fails"
        );
        let db = WorkbenchDb::open(&server.db_path).expect("open db");
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta.thinking_level, None);
        assert_eq!(meta.permission_mode, None);
        assert_eq!(meta.native_session_id, None);
        let mut drift = Vec::new();
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match &seq.event {
                CoreEvent::ThreadConfigUpdated { .. }
                | CoreEvent::SessionModeUpdated { .. }
                | CoreEvent::NativeSessionUpdated { .. }
                | CoreEvent::ModelsLoaded { .. }
                | CoreEvent::ThinkingLevelsLoaded { .. } => {
                    drift.push(format!("{:?}", seq.event));
                }
                _ => {}
            }
        }
        assert!(drift.is_empty(), "P1-R5-01A: zero drift events allowed: {drift:?}");
        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    // Part B: ACP advertises real `model` `configOptions` but keeps `currentValue = "gemini-3-pro"`
    // in `session/set_config_option` reply -> MUST detect mismatch and FAIL explicitly!
    {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = make_r5_model_failure_acp_factory(
            R5ModelSwitchMockBehavior::RefusesModelSwitchStaysGemini,
            Arc::clone(&recorded),
        );
        let server = spawn_peer_node_with_factories(&dir, "srv-r5-01b", None, Some(factory));
        let client = spawn_peer_node(&dir, "cli-r5-01b", None);
        mutually_pair(&server, &client);
        let (ws_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r5-01b"), "sws-r5-01b");
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        server
            .handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id,
                title: "R5-01B Stuck Model".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: None,
                native_session_id: None,
            })
            .unwrap();
        let tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R5-01B Stuck Model" => {
                Some(t.id)
            }
            _ => None,
        });
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("claude-sonnet-4-5".into()),
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("ACP staying on gemini-3-pro must fail combined update")
        });
        assert_eq!(err.status_code, 400);
        assert!(
            recorded
                .lock()
                .unwrap()
                .iter()
                .any(|(_, cfg, val)| cfg == "model" && val == "claude-sonnet-4-5"),
            "P1-R5-01B: must have attempted real session/set_config_option(model, claude-sonnet-4-5)"
        );
        assert!(!server.handle.test_has_live_agy_client(&tid));
        let db = WorkbenchDb::open(&server.db_path).expect("open db");
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta.permission_mode, None);
        assert_eq!(meta.native_session_id, None);
        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    // Part C1: Cold-resume empty-catalog compatibility — `session/load` omits BOTH `models` and
    // `configOptions` -> same-family combined update preserves cold-resume empty-catalog compat.
    {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = make_r5_model_failure_acp_factory(
            R5ModelSwitchMockBehavior::ColdLoadEmptyCatalogNoCurrentModel,
            Arc::clone(&recorded),
        );
        let server = spawn_peer_node_with_factories(&dir, "srv-r5-01c1", None, Some(factory));
        let client = spawn_peer_node(&dir, "cli-r5-01c1", None);
        mutually_pair(&server, &client);
        let (ws_id, sws_id) =
            open_shared_workspace(&server, &dir.join("ws-r5-01c1"), "sws-r5-01c1");
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        server
            .handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id,
                title: "R5-01C1 Cold Empty".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: None,
                native_session_id: Some("agy-cold-empty-1".into()),
            })
            .unwrap();
        let tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R5-01C1 Cold Empty" => {
                Some(t.id)
            }
            _ => None,
        });
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

        let ok = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect("pure empty-catalog cold-resume must remain compatible")
        });
        assert_eq!(ok.permission_mode.as_deref(), Some("plan"));
        assert_eq!(ok.model_id.as_deref(), Some("gemini-3-flash"));
        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    // Part C2: Cold-resume `session/load` reports conflicting `currentModelId: "gemini-3-pro"`
    // with empty `configOptions` and rejects switch -> MUST FAIL instead of claiming switched!
    {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let factory = make_r5_model_failure_acp_factory(
            R5ModelSwitchMockBehavior::ColdLoadConflictingModelNoConfigOptions,
            Arc::clone(&recorded),
        );
        let server = spawn_peer_node_with_factories(&dir, "srv-r5-01c2", None, Some(factory));
        let client = spawn_peer_node(&dir, "cli-r5-01c2", None);
        mutually_pair(&server, &client);
        let (ws_id, sws_id) =
            open_shared_workspace(&server, &dir.join("ws-r5-01c2"), "sws-r5-01c2");
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        server
            .handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id,
                title: "R5-01C2 Cold Conflict".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: None,
                native_session_id: Some("agy-cold-conflict-1".into()),
            })
            .unwrap();
        let tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R5-01C2 Cold Conflict" => {
                Some(t.id)
            }
            _ => None,
        });
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("cold-resume with conflicting currentModelId and unsupported switch must fail")
        });
        assert_eq!(err.status_code, 400);
        assert!(!server.handle.test_has_live_agy_client(&tid));
        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r5_02_combined_update_merges_deferred_catalog_and_suppresses_on_thinking_failure() {
    let dir = wo211a_temp_dir("p1-r5-02-deferred-catalog");
    let recorded_set_config = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let recorded_ref = Arc::clone(&recorded_set_config);
    let session_seq = Arc::new(AtomicU64::new(1));

    let dynamic_catalog_factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let recorded = Arc::clone(&recorded_ref);
        let sess_seq = Arc::clone(&session_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r5-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r5-02 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let mut current_model = "gemini-3-pro".to_string();
            let mut current_thought = "medium".to_string();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            // Dynamic catalog: Gemini starts with 2 models + `[low, medium]`; switching to
            // `claude-sonnet-4-5` reveals `claude-opus-4-6-dynamic` + `[medium, high, xhigh]`.
            let make_dynamic_config_options = |model: &str, thought: &str| {
                if model == "claude-sonnet-4-5" {
                    json!([
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": model,
                            "options": [
                                { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" },
                                { "value": "claude-opus-4-6-dynamic", "name": "Claude Opus 4.6 Dynamic" }
                            ]
                        },
                        {
                            "id": "thought_level",
                            "name": "Thought Level",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": thought,
                            "options": [
                                { "value": "medium", "name": "Medium" },
                                { "value": "high", "name": "High" },
                                { "value": "xhigh", "name": "XHigh" }
                            ]
                        }
                    ])
                } else {
                    json!([
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": model,
                            "options": [
                                { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                            ]
                        },
                        {
                            "id": "thought_level",
                            "name": "Thought Level",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": thought,
                            "options": [
                                { "value": "low", "name": "Low" },
                                { "value": "medium", "name": "Medium" }
                            ]
                        }
                    ])
                }
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r5-02-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = sess_seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r5-02-sess-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": current_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_dynamic_config_options(&current_model, &current_thought)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let cfg = params["configId"].as_str().unwrap_or("").to_string();
                        let val = params["value"].as_str().unwrap_or("").to_string();
                        recorded.lock().unwrap().push((sid, cfg.clone(), val.clone()));
                        if cfg == "thought_level" && val == "xhigh" {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32002, "message": "mock ACP rejected thought_level 'xhigh'" }
                                }),
                            );
                        } else {
                            if cfg == "model" {
                                current_model = val;
                            } else if cfg == "thought_level" {
                                current_thought = val;
                            }
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "configOptions": make_dynamic_config_options(&current_model, &current_thought)
                                    }
                                }),
                            );
                        }
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server =
        spawn_peer_node_with_factories(&dir, "srv-r5-02", None, Some(dynamic_catalog_factory));
    let client = spawn_peer_node(&dir, "cli-r5-02", None);
    mutually_pair(&server, &client);
    let (ws_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r5-02"), "sws-r5-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    // Seed baseline shared catalog to prove failed combined update does NOT pollute it.
    server
        .handle
        .peer_shared
        .set_live_catalog_models(HarnessKind::Agy, vec!["gemini-3-pro".into()]);

    server
        .handle
        .try_send(UiCommand::CreateThread {
            workspace_id: ws_id,
            title: "R5-02 Dynamic Catalog".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            native_session_id: None,
        })
        .unwrap();
    let tid = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R5-02 Dynamic Catalog" => {
            Some(t.id)
        }
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Part A: Model switch succeeds (returning dynamic `claude-opus-4-6-dynamic` catalog), then
    // thinking_level `"xhigh"` fails -> ZERO ModelsLoaded/ThinkingLevelsLoaded events and ZERO
    // shared catalog pollution!
    let err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::XHigh),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("rejected thinking_level after model switch must fail combined update")
    });
    assert_eq!(err.status_code, 400);
    assert!(
        err.message.contains("mock ACP rejected thought_level 'xhigh'"),
        "unexpected error: {}",
        err.message
    );
    {
        let calls = recorded_set_config.lock().unwrap();
        assert!(
            calls.iter().any(|(_, c, v)| c == "model" && v == "claude-sonnet-4-5"),
            "precondition: model switch must have succeeded before thought_level failed: {calls:?}"
        );
        assert!(
            calls.iter().any(|(_, c, v)| c == "thought_level" && v == "xhigh"),
            "precondition: thought_level 'xhigh' must have been sent: {calls:?}"
        );
    }
    let mut leaked_catalog_events = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        match &seq.event {
            CoreEvent::ModelsLoaded { .. }
            | CoreEvent::ThinkingLevelsLoaded { .. }
            | CoreEvent::ThreadConfigUpdated { .. }
            | CoreEvent::SessionModeUpdated { .. }
            | CoreEvent::NativeSessionUpdated { .. } => {
                leaked_catalog_events.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        leaked_catalog_events.is_empty(),
        "P1-R5-02(A): failed thinking_level after model switch must emit ZERO catalog/config/mode events: {leaked_catalog_events:?}"
    );
    assert_eq!(
        server
            .handle
            .peer_shared
            .live_catalog_models(HarnessKind::Agy),
        vec!["gemini-3-pro".to_string()],
        "P1-R5-02(A): shared live catalog MUST NOT be polluted by failed combined update"
    );
    assert!(!server.handle.test_has_live_agy_client(&tid));

    // Part B: Full combined update `{ claude-sonnet-4-5, High, plan }` succeeds -> MUST emit
    // ModelsLoaded & ThinkingLevelsLoaded ONCE with the NEW dynamic catalog (never overwritten
    // by the stale `session/new` catalog)!
    let ok = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("full combined update with dynamic catalog must succeed")
    });
    assert_eq!(ok.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(ok.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(ok.permission_mode.as_deref(), Some("plan"));

    let mut models_loaded_events: Vec<Vec<crate::model::ModelOption>> = Vec::new();
    let mut thinking_loaded_events: Vec<Vec<ThinkingLevel>> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
            match seq.event {
                CoreEvent::ModelsLoaded {
                    harness: HarnessKind::Agy,
                    models,
                } => models_loaded_events.push(models),
                CoreEvent::ThinkingLevelsLoaded {
                    harness: HarnessKind::Agy,
                    levels,
                } => thinking_loaded_events.push(levels),
                _ => {}
            }
        } else if !models_loaded_events.is_empty() && !thinking_loaded_events.is_empty() {
            break;
        }
    }
    assert_eq!(
        models_loaded_events.len(),
        1,
        "P1-R5-02(B): expected EXACTLY 1 ModelsLoaded event (no stale overwrite): {models_loaded_events:?}"
    );
    assert_eq!(
        thinking_loaded_events.len(),
        1,
        "P1-R5-02(B): expected EXACTLY 1 ThinkingLevelsLoaded event (no stale overwrite): {thinking_loaded_events:?}"
    );
    let final_model_ids: Vec<String> = models_loaded_events[0]
        .iter()
        .map(|m| m.id.clone())
        .collect();
    assert_eq!(
        final_model_ids,
        vec![
            "gemini-3-pro".to_string(),
            "claude-sonnet-4-5".to_string(),
            "claude-opus-4-6-dynamic".to_string()
        ],
        "P1-R5-02(B): final emitted ModelsLoaded must reflect post-switch dynamic catalog"
    );
    assert_eq!(
        thinking_loaded_events[0],
        vec![
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh
        ],
        "P1-R5-02(B): final emitted ThinkingLevelsLoaded must reflect post-switch dynamic levels, NOT stale [Low, Medium]"
    );
    let claude_entry = models_loaded_events[0]
        .iter()
        .find(|m| m.id == "claude-sonnet-4-5")
        .expect("claude-sonnet-4-5 entry");
    assert_eq!(
        claude_entry.supported_thinking_levels,
        vec![
            ThinkingLevel::Medium,
            ThinkingLevel::High,
            ThinkingLevel::XHigh
        ]
    );
    assert_eq!(
        server
            .handle
            .peer_shared
            .live_catalog_models(HarnessKind::Agy),
        vec![
            "gemini-3-pro".to_string(),
            "claude-sonnet-4-5".to_string(),
            "claude-opus-4-6-dynamic".to_string()
        ],
        "P1-R5-02(B): shared live catalog must hold the final post-switch models"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r5_03_commit_deferred_agy_ensure_propagates_sqlite_errors_without_false_success() {
    let dir = wo211a_temp_dir("p1-r5-03-sqlite-commit-errors");
    let log = Arc::new(Mutex::new(R4AcpMockLog::default()));
    let rejected_modes = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
    let agy_factory = make_r4_acp_factory(Arc::clone(&log), Arc::clone(&rejected_modes), false);

    let server = spawn_peer_node_with_factories(&dir, "srv-r5-03", None, Some(agy_factory));
    let client = spawn_peer_node(&dir, "cli-r5-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r5-03"), "sws-r5-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Seed a Gemini thread with a bound `native_session_id` and completed Turn 1.
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed bound gemini session for r5-03".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create agy thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let orig_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .expect("thread meta");
    let orig_sid = orig_meta
        .native_session_id
        .clone()
        .expect("bound native_session_id");
    let orig_epoch = query_native_epoch(&db, &tid);
    let orig_journal = query_journal_event_types(&db, &tid);

    // Seed pending_mode_restore so we verify it is NEVER cleared when deferred commit fails.
    server
        .handle
        .test_set_agy_pending_mode_restore(&tid, Some("plan".into()));

    // Part A: Inject SQLite failure on `threads.native_session_id` update inside
    // `commit_deferred_agy_ensure` -> MUST propagate 500 store_error, roll back `model_id`,
    // `thinking_level`, `permission_mode`, AND `native_epoch`, emit ZERO false success events,
    // and preserve `agy_pending_mode_restore`!
    db.conn()
        .execute_batch(&format!(
            "CREATE TRIGGER wo211a_r5_03_fail_native_sid
             BEFORE UPDATE OF native_session_id ON threads
             WHEN NEW.id = '{tid}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected native_session_id write failure');
             END;"
        ))
        .expect("install native_session_id trigger");

    let err_sid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("SQLite failure on native_session_id MUST NOT return false RPC success")
    });
    assert_eq!(err_sid.status_code, 500);
    assert_eq!(err_sid.code, "store_error");
    assert!(
        err_sid
            .message
            .contains("injected native_session_id write failure"),
        "expected injected SQLite error detail, got: {}",
        err_sid.message
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R5-03(A): temporary client must be torn down on commit DbError"
    );
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("plan"),
        "P1-R5-03(A): agy_pending_mode_restore must NOT be cleared on DbError"
    );
    let mut false_events_a = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        match &seq.event {
            CoreEvent::NativeSessionUpdated { .. }
            | CoreEvent::SessionModeUpdated { .. }
            | CoreEvent::ThreadConfigUpdated { .. }
            | CoreEvent::ModelsLoaded { .. }
            | CoreEvent::ThinkingLevelsLoaded { .. }
            | CoreEvent::AgyModesLoaded { .. } => {
                false_events_a.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        false_events_a.is_empty(),
        "P1-R5-03(A): ZERO false success events allowed when SQLite native_session_id write fails: {false_events_a:?}"
    );
    let meta_after_a = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_after_a.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_a.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_after_a.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        meta_after_a.native_session_id.as_deref(),
        Some(orig_sid.as_str())
    );
    assert_eq!(
        query_native_epoch(&db, &tid),
        orig_epoch,
        "P1-R5-03(A): native_epoch must atomically roll back when native_session_id write fails"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid),
        orig_journal,
        "P1-R5-03(A): event_journal must remain untouched on commit DbError"
    );

    // Part B: Drop native_session_id trigger, inject failure on `thread_context_states.native_epoch`
    // -> MUST also propagate 500 store_error and emit ZERO false success events!
    db.conn()
        .execute_batch(&format!(
            "DROP TRIGGER wo211a_r5_03_fail_native_sid;
             CREATE TRIGGER wo211a_r5_03_fail_native_epoch
             BEFORE UPDATE OF native_epoch ON thread_context_states
             WHEN NEW.thread_id = '{tid}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected native_epoch write failure');
             END;"
        ))
        .expect("install native_epoch trigger");

    let err_epoch = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("SQLite failure on native_epoch MUST NOT return false RPC success")
    });
    assert_eq!(err_epoch.status_code, 500);
    assert_eq!(err_epoch.code, "store_error");
    assert!(
        err_epoch
            .message
            .contains("injected native_epoch write failure"),
        "expected injected native_epoch SQLite error detail, got: {}",
        err_epoch.message
    );
    assert!(!server.handle.test_has_live_agy_client(&tid));
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("plan"),
        "P1-R5-03(B): agy_pending_mode_restore must NOT be cleared on native_epoch DbError"
    );
    let mut false_events_b = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        match &seq.event {
            CoreEvent::NativeSessionUpdated { .. }
            | CoreEvent::SessionModeUpdated { .. }
            | CoreEvent::ThreadConfigUpdated { .. }
            | CoreEvent::ModelsLoaded { .. }
            | CoreEvent::ThinkingLevelsLoaded { .. } => {
                false_events_b.push(format!("{:?}", seq.event));
            }
            _ => {}
        }
    }
    assert!(
        false_events_b.is_empty(),
        "P1-R5-03(B): ZERO false success events allowed when native_epoch write fails: {false_events_b:?}"
    );
    let meta_after_b = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_after_b.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_b.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_after_b.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        meta_after_b.native_session_id.as_deref(),
        Some(orig_sid.as_str())
    );
    assert_eq!(query_native_epoch(&db, &tid), orig_epoch);

    // Part C: Drop trigger and retry -> full commit succeeds cleanly!
    db.conn()
        .execute_batch("DROP TRIGGER wo211a_r5_03_fail_native_epoch;")
        .expect("drop native_epoch trigger");

    let ok = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("retry after clearing SQLite failure must commit cleanly")
    });
    assert_eq!(ok.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(ok.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(ok.permission_mode.as_deref(), Some("plan"));
    assert_eq!(query_native_epoch(&db, &tid), orig_epoch + 1);
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid),
        None,
        "P1-R5-03(C): agy_pending_mode_restore must be cleared after successful commit"
    );
    let final_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    let committed_sid = final_meta
        .native_session_id
        .clone()
        .expect("P1-R5-03(C): committed Claude session id must be bound in SQLite");
    assert_ne!(committed_sid, orig_sid);
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R9: multi-step model+thinking commit must gracefully recycle the idle ACP client"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan")
    );
    {
        let log_guard = log.lock().unwrap();
        assert!(
            log_guard.created_sessions.contains(&committed_sid),
            "P1-R5-03(C): bound native_session_id must match a created session: {committed_sid}"
        );
        assert!(
            !log_guard.closed_sessions.contains(&committed_sid),
            "P1-R5-03(C): graceful recycle must never call session/close on bound session"
        );
    }

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r6_01_strict_model_confirmation_rejects_active_foreground_and_post_thinking_drift() {
    let dir = wo211a_temp_dir("p1-r6-01-strict-model-confirm");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Path A1 + A2: Active foreground turn AND pending user interaction MUST reject strict remote
    // `model_id` switch explicitly without mutating SQLite or emitting false success events.
    {
        let (release_tx, release_rx) = flume::bounded::<()>(4);
        let release_rx = Arc::new(release_rx);
        let prompt_started_tx_slot = Arc::new(Mutex::new(None::<flume::Sender<()>>));
        let (prompt_started_tx, prompt_started_rx) = flume::bounded::<()>(2);
        *prompt_started_tx_slot.lock().unwrap() = Some(prompt_started_tx);
        let recorded_rpcs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let recorded_ref = Arc::clone(&recorded_rpcs);
        let sess_seq = Arc::new(AtomicU64::new(1));

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let release_rx = Arc::clone(&release_rx);
            let prompt_started_slot = Arc::clone(&prompt_started_tx_slot);
            let recorded = Arc::clone(&recorded_ref);
            let seq = Arc::clone(&sess_seq);
            let launched_skip = req.require_skip_permissions;
            let (c2s_read, c2s_write) = std::io::pipe().expect("r6-01a c2s pipe");
            let (s2c_read, s2c_write) = std::io::pipe().expect("r6-01a s2c pipe");
            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut active_sid = String::new();
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    let _ = w.write_all(s.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                };
                let make_opts = |m: &str, t: &str| {
                    json!([
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": m,
                            "options": [
                                { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                            ]
                        },
                        {
                            "id": "thought_level",
                            "name": "Thought Level",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": t,
                            "options": [
                                { "value": "medium", "name": "Medium" },
                                { "value": "high", "name": "High" }
                            ]
                        }
                    ])
                };
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        line.clear();
                        continue;
                    };
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "protocolVersion": 1,
                                    "agentInfo": { "name": "wo211a-r6-01a-mock", "version": "1.7.0" },
                                    "agentCapabilities": {
                                        "loadSession": true,
                                        "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                    }
                                }
                            }),
                        ),
                        "session/new" => {
                            let n = seq.fetch_add(1, Ordering::SeqCst);
                            active_sid = format!("agy-r6-01a-sess-{n}");
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": active_sid,
                                        "models": {
                                            "currentModelId": "gemini-3-pro",
                                            "availableModels": [
                                                { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                                { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                            ]
                                        },
                                        "modes": {
                                            "currentModeId": "default",
                                            "availableModes": [
                                                { "id": "default", "name": "Default" },
                                                { "id": "plan", "name": "Plan" }
                                            ]
                                        },
                                        "configOptions": make_opts("gemini-3-pro", "medium")
                                    }
                                }),
                            );
                        }
                        "session/prompt" => {
                            let text = params["prompt"]
                                .as_array()
                                .and_then(|arr| arr.first())
                                .and_then(|p| p["text"].as_str())
                                .unwrap_or("");
                            if text.contains("HOLD_TURN") {
                                if let Some(tx) = prompt_started_slot.lock().unwrap().take() {
                                    let _ = tx.send(());
                                }
                                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": active_sid,
                                            "update": {
                                                "sessionUpdate": "agent_message_chunk",
                                                "content": { "type": "text", "text": "held-turn-done" }
                                            }
                                        }
                                    }),
                                );
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "result": { "stopReason": "end_turn" }
                                    }),
                                );
                                // Emit a pending permission interaction AFTER the turn completes so
                                // `active_agy_turns` is cleared while `pending_agy_interactions` is 1.
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": 9101,
                                        "method": "session/request_permission",
                                        "params": {
                                            "sessionId": active_sid,
                                            "toolCall": {
                                                "toolCallId": "call-r6-01a",
                                                "name": "run_command",
                                                "kind": "execute",
                                                "args": { "CommandLine": "echo r6-01a" }
                                            },
                                            "options": [
                                                { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                            ]
                                        }
                                    }),
                                );
                            } else {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "result": { "stopReason": "end_turn" }
                                    }),
                                );
                            }
                        }
                        "session/set_mode" => {
                            let mode = params["modeId"].as_str().unwrap_or("").to_string();
                            recorded.lock().unwrap().push(("session/set_mode".into(), mode));
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                        }
                        "session/set_config_option" => {
                            let cfg = params["configId"].as_str().unwrap_or("");
                            let val = params["value"].as_str().unwrap_or("");
                            recorded
                                .lock()
                                .unwrap()
                                .push(("session/set_config_option".into(), format!("{cfg}={val}")));
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts("gemini-3-pro", "medium") }
                                }),
                            );
                        }
                        _ => {
                            if let Some(id_val) = id {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                            }
                        }
                    }
                    line.clear();
                }
            });
            Ok(AgyClient::from_io_with_skip_permissions(
                s2c_read,
                c2s_write,
                launched_skip,
            ))
        });

        let server = spawn_peer_node_with_factories(&dir, "srv-r6-01a", None, Some(factory));
        let client = spawn_peer_node(&dir, "cli-r6-01a", None);
        mutually_pair(&server, &client);
        let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r6-01a"), "sws-r6-01a");
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        let tid = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            let created = rpc
                .create_thread(&RemoteCreateThreadParams {
                    shared_workspace_id: sws_id.clone(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-3-pro".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    first_prompt: "HOLD_TURN".into(),
                    client_op_id: None,
                    references: Vec::new(),
                    annotations: Vec::new(),
                    creation_intent: Some("interactive".into()),
                    image_attachments: Vec::new(),
                    file_attachments: Vec::new(),
                    permission_mode: Some("default".into()),
                })
                .await
                .expect("create active agy thread");
            created.thread_id
        });
        prompt_started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock must receive active HOLD_TURN prompt");
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
        recorded_rpcs.lock().unwrap().clear();

        // Path A1: Active turn running -> BOTH combined and model-only strict updates MUST be rejected!
        for req in [
            RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("claude-sonnet-4-5".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: Some("plan".into()),
            },
            RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: None,
                permission_mode: None,
            },
        ] {
            let err = rt.block_on(async {
                let rpc = connect_rpc_client(&client, &server).await;
                rpc.update_thread_config(&req)
                    .await
                    .expect_err("strict model switch during active turn must be rejected")
            });
            assert_eq!(err.status_code, 409);
            assert_eq!(err.code, "config_update_failed");
        }
        assert!(
            recorded_rpcs.lock().unwrap().is_empty(),
            "P1-R6-01(A1): must not send any live set_mode/set_config_option during active turn: {:?}",
            recorded_rpcs.lock().unwrap()
        );
        let db = WorkbenchDb::open(&server.db_path).expect("open db");
        let meta_a1 = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta_a1.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta_a1.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta_a1.permission_mode.as_deref(), Some("default"));
        let mut spurious_a1 = Vec::new();
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            if matches!(
                seq.event,
                CoreEvent::ThreadConfigUpdated { .. } | CoreEvent::SessionModeUpdated { .. }
            ) {
                spurious_a1.push(format!("{:?}", seq.event));
            }
        }
        assert!(
            spurious_a1.is_empty(),
            "P1-R6-01(A1): zero false success events allowed: {spurious_a1:?}"
        );

        // Release the turn so `active_agy_turns` clears while `pending_agy_interactions` stays at 1.
        release_tx.send(()).unwrap();
        recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: crate::model::ThreadRunState::Completed,
                ..
            } if thread_id == tid => Some(()),
            _ => None,
        });
        let wait_interaction = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_interaction
            && server.handle.test_agy_pending_interaction_count(&tid) == 0
        {
            let _ = server.handle.recv_event_timeout(Duration::from_millis(30));
        }
        assert_eq!(
            server.handle.test_agy_pending_interaction_count(&tid),
            1,
            "precondition: pending interaction must remain open after turn completion"
        );
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
        recorded_rpcs.lock().unwrap().clear();

        // Path A2: Pending user interaction (no active turn) -> MUST also reject strict model switch!
        let err_a2 = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("strict model switch with pending interaction must be rejected")
        });
        assert_eq!(err_a2.status_code, 409);
        assert_eq!(err_a2.code, "config_update_failed");
        assert!(recorded_rpcs.lock().unwrap().is_empty());
        let meta_a2 = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta_a2.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta_a2.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta_a2.permission_mode.as_deref(), Some("default"));
        let mut spurious_a2 = Vec::new();
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            if matches!(
                seq.event,
                CoreEvent::ThreadConfigUpdated { .. } | CoreEvent::SessionModeUpdated { .. }
            ) {
                spurious_a2.push(format!("{:?}", seq.event));
            }
        }
        assert!(
            spurious_a2.is_empty(),
            "P1-R6-01(A2): zero false success events allowed: {spurious_a2:?}"
        );

        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    // Path B1 + B2: Thinking-level `session/set_config_option` returns full `configOptions` whose
    // `model.currentValue` drifted away from the requested target model -> MUST fail & roll back!
    {
        #[derive(Default)]
        struct DriftState {
            current_mode: String,
            current_model: String,
            current_thought: String,
            calls: Vec<(String, String)>,
        }
        let drift_state = Arc::new(Mutex::new(DriftState {
            current_mode: "default".into(),
            current_model: "gemini-3-pro".into(),
            current_thought: "medium".into(),
            calls: Vec::new(),
        }));
        let state_ref = Arc::clone(&drift_state);
        let sess_seq = Arc::new(AtomicU64::new(1));

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let state = Arc::clone(&state_ref);
            let seq = Arc::clone(&sess_seq);
            let launched_skip = req.require_skip_permissions;
            let (c2s_read, c2s_write) = std::io::pipe().expect("r6-01b c2s pipe");
            let (s2c_read, s2c_write) = std::io::pipe().expect("r6-01b s2c pipe");
            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut cur_model = "gemini-3-pro".to_string();
                let mut cur_thought = "medium".to_string();
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    let _ = w.write_all(s.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                };
                let make_opts = |m: &str, t: &str| {
                    json!([
                        {
                            "id": "model",
                            "name": "Model",
                            "category": "model",
                            "type": "select",
                            "currentValue": m,
                            "options": [
                                { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                            ]
                        },
                        {
                            "id": "thought_level",
                            "name": "Thought Level",
                            "category": "thought_level",
                            "type": "select",
                            "currentValue": t,
                            "options": [
                                { "value": "medium", "name": "Medium" },
                                { "value": "high", "name": "High" }
                            ]
                        }
                    ])
                };
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        line.clear();
                        continue;
                    };
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "protocolVersion": 1,
                                    "agentInfo": { "name": "wo211a-r6-01b-mock", "version": "1.7.0" },
                                    "agentCapabilities": {
                                        "loadSession": true,
                                        "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                    }
                                }
                            }),
                        ),
                        "session/new" => {
                            let n = seq.fetch_add(1, Ordering::SeqCst);
                            let active_sid = format!("agy-r6-01b-sess-{n}");
                            cur_model = "gemini-3-pro".to_string();
                            cur_thought = "medium".to_string();
                            let cur_mode = "default".to_string();
                            {
                                let mut g = state.lock().unwrap();
                                g.current_mode = cur_mode.clone();
                                g.current_model = cur_model.clone();
                                g.current_thought = cur_thought.clone();
                            }
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": active_sid,
                                        "models": {
                                            "currentModelId": cur_model,
                                            "availableModels": [
                                                { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                                { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                            ]
                                        },
                                        "modes": {
                                            "currentModeId": cur_mode,
                                            "availableModes": [
                                                { "id": "default", "name": "Default" },
                                                { "id": "plan", "name": "Plan" }
                                            ]
                                        },
                                        "configOptions": make_opts(&cur_model, &cur_thought)
                                    }
                                }),
                            );
                        }
                        "session/set_mode" => {
                            let cur_mode = params["modeId"].as_str().unwrap_or("default").to_string();
                            {
                                let mut g = state.lock().unwrap();
                                g.current_mode = cur_mode.clone();
                                g.calls.push(("mode".into(), cur_mode));
                            }
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                        }
                        "session/set_config_option" => {
                            let cfg = params["configId"].as_str().unwrap_or("").to_string();
                            let val = params["value"].as_str().unwrap_or("").to_string();
                            if cfg == "model" {
                                cur_model = val.clone();
                            } else if cfg == "thought_level" {
                                cur_thought = val.clone();
                                // Simulate ACP drifting the model back to `gemini-3-pro` when
                                // switching thinking_level to `"high"`!
                                if val == "high" {
                                    cur_model = "gemini-3-pro".to_string();
                                }
                            }
                            {
                                let mut g = state.lock().unwrap();
                                g.current_model = cur_model.clone();
                                g.current_thought = cur_thought.clone();
                                g.calls.push((cfg, val));
                            }
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts(&cur_model, &cur_thought) }
                                }),
                            );
                        }
                        "session/prompt" => {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                        _ => {
                            if let Some(id_val) = id {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                            }
                        }
                    }
                    line.clear();
                }
            });
            Ok(AgyClient::from_io_with_skip_permissions(
                s2c_read,
                c2s_write,
                launched_skip,
            ))
        });

        let server = spawn_peer_node_with_factories(&dir, "srv-r6-01b", None, Some(factory));
        let client = spawn_peer_node(&dir, "cli-r6-01b", None);
        mutually_pair(&server, &client);
        let (ws_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r6-01b"), "sws-r6-01b");
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        // Path B1: Fresh temporary ACP client — model switches to `claude-sonnet-4-5`, then
        // `thought_level = High` drifts `model.currentValue` back to `gemini-3-pro` -> MUST FAIL!
        server
            .handle
            .try_send(UiCommand::CreateThread {
                workspace_id: ws_id,
                title: "R6-01B1 Fresh Drift".into(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                native_session_id: None,
            })
            .unwrap();
        let tid_b1 = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadCreated { thread: t, .. } if t.title == "R6-01B1 Fresh Drift" => {
                Some(t.id)
            }
            _ => None,
        });
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

        let err_b1 = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid_b1.clone(),
                model_id: Some("claude-sonnet-4-5".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("post-thinking model drift MUST fail combined update")
        });
        assert_eq!(err_b1.status_code, 400);
        assert_eq!(err_b1.code, "config_update_failed");
        assert!(!server.handle.test_has_live_agy_client(&tid_b1));
        let db = WorkbenchDb::open(&server.db_path).expect("open db");
        let meta_b1 = db
            .get_thread_metadata(&tid_b1, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta_b1.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta_b1.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta_b1.permission_mode, None);
        assert_eq!(meta_b1.native_session_id, None);

        // Path B2: Reused live ACP client — model switches `gemini-3-pro -> gemini-3-flash`, then
        // `thought_level = High` drifts model back -> MUST fail, directly tear down the reused
        // client WITHOUT sending compensating RPCs, and restore pre-request memory snapshot!
        let tid_b2 = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            let created = rpc
                .create_thread(&RemoteCreateThreadParams {
                    shared_workspace_id: sws_id.clone(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-3-pro".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    first_prompt: "seed live client for r6-01b2".into(),
                    client_op_id: None,
                    references: Vec::new(),
                    annotations: Vec::new(),
                    creation_intent: Some("interactive".into()),
                    image_attachments: Vec::new(),
                    file_attachments: Vec::new(),
                    permission_mode: Some("default".into()),
                })
                .await
                .expect("create live agy thread");
            created.thread_id
        });
        recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: crate::model::ThreadRunState::Completed,
                ..
            } if thread_id == tid_b2 => Some(()),
            _ => None,
        });
        assert!(server.handle.test_has_live_agy_client(&tid_b2));
        let orig_opts_b2 = server
            .handle
            .test_agy_config_options(&tid_b2)
            .expect("precondition: live client has agy_config_options");
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
        drift_state.lock().unwrap().calls.clear();

        let err_b2 = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid_b2.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("reused client post-thinking model drift MUST fail and tear down")
        });
        assert_eq!(err_b2.status_code, 400);
        assert_eq!(err_b2.code, "config_update_failed");
        assert!(
            !server.handle.test_has_live_agy_client(&tid_b2),
            "P1-R6-01(B2)/R7: reused client must be directly torn down after live RPC failure"
        );
        {
            let g = drift_state.lock().unwrap();
            assert_eq!(
                g.calls,
                vec![
                    ("mode".to_string(), "plan".to_string()),
                    ("model".to_string(), "gemini-3-flash".to_string()),
                    ("thought_level".to_string(), "high".to_string()),
                ],
                "P1-R6-01(B2)/R7: ZERO compensating rollback RPCs may be sent on failure"
            );
        }
        assert_eq!(
            server.handle.test_agy_current_mode(&tid_b2).as_deref(),
            Some("default"),
            "P1-R6-01(B2)/R7: in-memory agy_current_modes must be restored to pre-request snapshot"
        );
        assert_eq!(
            server.handle.test_agy_config_options(&tid_b2),
            Some(orig_opts_b2),
            "P1-R6-01(B2)/R7: in-memory agy_config_options must be restored to pre-request snapshot"
        );
        let meta_b2 = db
            .get_thread_metadata(&tid_b2, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta_b2.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta_b2.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta_b2.permission_mode.as_deref(), Some("default"));
        let mut drift_events_b2 = Vec::new();
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(100)) {
            if matches!(
                seq.event,
                CoreEvent::ThreadConfigUpdated { .. }
                    | CoreEvent::SessionModeUpdated { .. }
                    | CoreEvent::ModelsLoaded { .. }
                    | CoreEvent::ThinkingLevelsLoaded { .. }
            ) {
                drift_events_b2.push(format!("{:?}", seq.event));
            }
        }
        assert!(
            drift_events_b2.is_empty(),
            "P1-R6-01(B2): zero drift events allowed: {drift_events_b2:?}"
        );

        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r6_02_suppresses_async_config_option_update_during_combined_update_and_rollback() {
    let dir = wo211a_temp_dir("p1-r6-02-suppress-async-config-update");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Test BOTH real ACP orderings:
    //   1) `notification_before_response = true`  (standard ACP: notify then reply)
    //   2) `notification_before_response = false` (race order: reply then immediate async notify)
    for notification_before_response in [true, false] {
        let tag = if notification_before_response {
            "before"
        } else {
            "after"
        };
        let sess_seq = Arc::new(AtomicU64::new(1));
        let persisted_sessions: Arc<
            Mutex<std::collections::HashMap<String, (String, String, String)>>,
        > = Arc::new(Mutex::new(std::collections::HashMap::new()));

        let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
            let seq = Arc::clone(&sess_seq);
            let persisted = Arc::clone(&persisted_sessions);
            let launched_skip = req.require_skip_permissions;
            let (c2s_read, c2s_write) = std::io::pipe().expect("r6-02 c2s pipe");
            let (s2c_read, s2c_write) = std::io::pipe().expect("r6-02 s2c pipe");
            thread::spawn(move || {
                let mut br = BufReader::new(c2s_read);
                let mut w = s2c_write;
                let mut line = String::new();
                let mut active_sid = String::new();
                let mut cur_model = "gemini-3-pro".to_string();
                let mut cur_thought = "medium".to_string();
                let mut cur_mode = "default".to_string();
                let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                    let s = serde_json::to_string(&val).unwrap();
                    let _ = w.write_all(s.as_bytes());
                    let _ = w.write_all(b"\n");
                    let _ = w.flush();
                };
                let make_opts = |m: &str, t: &str, external_extra: bool| {
                    if external_extra {
                        json!([
                            {
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": m,
                                "options": [
                                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                    { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" },
                                    { "value": "claude-external-pushed", "name": "Claude External Pushed" }
                                ]
                            },
                            {
                                "id": "thought_level",
                                "name": "Thought Level",
                                "category": "thought_level",
                                "type": "select",
                                "currentValue": t,
                                "options": [
                                    { "value": "medium", "name": "Medium" },
                                    { "value": "high", "name": "High" }
                                ]
                            }
                        ])
                    } else if m == "claude-sonnet-4-5" {
                        json!([
                            {
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": m,
                                "options": [
                                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                    { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" },
                                    { "value": "claude-opus-4-6-dynamic", "name": "Claude Opus 4.6 Dynamic" }
                                ]
                            },
                            {
                                "id": "thought_level",
                                "name": "Thought Level",
                                "category": "thought_level",
                                "type": "select",
                                "currentValue": t,
                                "options": [
                                    { "value": "medium", "name": "Medium" },
                                    { "value": "high", "name": "High" },
                                    { "value": "xhigh", "name": "XHigh" }
                                ]
                            }
                        ])
                    } else if m == "gemini-3-flash" {
                        json!([
                            {
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": m,
                                "options": [
                                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                    { "value": "gemini-3-flash-extra", "name": "Gemini 3 Flash Extra" }
                                ]
                            },
                            {
                                "id": "thought_level",
                                "name": "Thought Level",
                                "category": "thought_level",
                                "type": "select",
                                "currentValue": t,
                                "options": [
                                    { "value": "medium", "name": "Medium" },
                                    { "value": "high", "name": "High" },
                                    { "value": "xhigh", "name": "XHigh" }
                                ]
                            }
                        ])
                    } else {
                        json!([
                            {
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": m,
                                "options": [
                                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                    { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                ]
                            },
                            {
                                "id": "thought_level",
                                "name": "Thought Level",
                                "category": "thought_level",
                                "type": "select",
                                "currentValue": t,
                                "options": [
                                    { "value": "low", "name": "Low" },
                                    { "value": "medium", "name": "Medium" }
                                ]
                            }
                        ])
                    }
                };
                while br.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        line.clear();
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                        line.clear();
                        continue;
                    };
                    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                    let id = msg.get("id").cloned();
                    match method {
                        "initialize" => send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "protocolVersion": 1,
                                    "agentInfo": { "name": "wo211a-r6-02-mock", "version": "1.7.0" },
                                    "agentCapabilities": {
                                        "loadSession": true,
                                        "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                    }
                                }
                            }),
                        ),
                        "session/new" => {
                            let n = seq.fetch_add(1, Ordering::SeqCst);
                            active_sid = format!("agy-r6-02-{tag}-sess-{n}");
                            cur_model = "gemini-3-pro".to_string();
                            cur_thought = "medium".to_string();
                            cur_mode = "default".to_string();
                            persisted.lock().unwrap().insert(
                                active_sid.clone(),
                                (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": active_sid,
                                        "models": {
                                            "currentModelId": cur_model,
                                            "availableModels": [
                                                { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                                { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                            ]
                                        },
                                        "modes": {
                                            "currentModeId": cur_mode,
                                            "availableModes": [
                                                { "id": "default", "name": "Default" },
                                                { "id": "plan", "name": "Plan" }
                                            ]
                                        },
                                        "configOptions": make_opts(&cur_model, &cur_thought, false)
                                    }
                                }),
                            );
                        }
                        "session/load" => {
                            active_sid = params["sessionId"]
                                .as_str()
                                .unwrap_or("agy-r6-02-loaded")
                                .to_string();
                            if let Some((m, t, mode)) =
                                persisted.lock().unwrap().get(&active_sid).cloned()
                            {
                                cur_model = m;
                                cur_thought = t;
                                cur_mode = mode;
                            }
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": active_sid,
                                        "models": {
                                            "currentModelId": cur_model,
                                            "availableModels": [
                                                { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                                { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                            ]
                                        },
                                        "modes": {
                                            "currentModeId": cur_mode,
                                            "availableModes": [
                                                { "id": "default", "name": "Default" },
                                                { "id": "plan", "name": "Plan" }
                                            ]
                                        },
                                        "configOptions": make_opts(&cur_model, &cur_thought, false)
                                    }
                                }),
                            );
                        }
                        "session/set_mode" => {
                            let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                            cur_mode = mode;
                            persisted.lock().unwrap().insert(
                                active_sid.clone(),
                                (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                            );
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                        }
                        "session/set_config_option" => {
                            let sid = params["sessionId"]
                                .as_str()
                                .unwrap_or(&active_sid)
                                .to_string();
                            let cfg = params["configId"].as_str().unwrap_or("");
                            let val = params["value"].as_str().unwrap_or("");
                            if cfg == "thought_level" && val == "xhigh" {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "error": { "code": -32002, "message": "mock ACP rejected xhigh" }
                                    }),
                                );
                            } else {
                                if cfg == "model" {
                                    cur_model = val.to_string();
                                } else if cfg == "thought_level" {
                                    cur_thought = val.to_string();
                                }
                                persisted.lock().unwrap().insert(
                                    sid.clone(),
                                    (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                                );
                                let opts = make_opts(&cur_model, &cur_thought, false);
                                let notif = json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "config_option_update",
                                            "configOptions": opts
                                        }
                                    }
                                });
                                let resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": opts }
                                });
                                if notification_before_response {
                                    send(&mut w, notif);
                                    send(&mut w, resp);
                                } else {
                                    send(&mut w, resp);
                                    send(&mut w, notif);
                                }
                            }
                        }
                        "session/prompt" => {
                            let text = params["prompt"]
                                .as_array()
                                .and_then(|arr| arr.first())
                                .and_then(|p| p["text"].as_str())
                                .unwrap_or("");
                            if text.contains("PUSH_EXTERNAL_CONFIG") {
                                send(
                                    &mut w,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": active_sid,
                                            "update": {
                                                "sessionUpdate": "config_option_update",
                                                "configOptions": make_opts(&cur_model, &cur_thought, true)
                                            }
                                        }
                                    }),
                                );
                            }
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                        _ => {
                            if let Some(id_val) = id {
                                send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                            }
                        }
                    }
                    line.clear();
                }
            });
            Ok(AgyClient::from_io_with_skip_permissions(
                s2c_read,
                c2s_write,
                launched_skip,
            ))
        });

        let server =
            spawn_peer_node_with_factories(&dir, &format!("srv-r6-02-{tag}"), None, Some(factory));
        let client = spawn_peer_node(&dir, &format!("cli-r6-02-{tag}"), None);
        mutually_pair(&server, &client);
        let (_, sws_id) = open_shared_workspace(
            &server,
            &dir.join(format!("ws-r6-02-{tag}")),
            &format!("sws-r6-02-{tag}"),
        );
        set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

        // Start a live reused Gemini client so BOTH reused-client rollback AND fresh cross-family
        // updates are exercised against real async `session/update(config_option_update)` frames!
        let tid = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            let created = rpc
                .create_thread(&RemoteCreateThreadParams {
                    shared_workspace_id: sws_id.clone(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-3-pro".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    first_prompt: "seed live client for r6-02".into(),
                    client_op_id: None,
                    references: Vec::new(),
                    annotations: Vec::new(),
                    creation_intent: Some("interactive".into()),
                    image_attachments: Vec::new(),
                    file_attachments: Vec::new(),
                    permission_mode: Some("default".into()),
                })
                .await
                .expect("create agy thread");
            created.thread_id
        });
        recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: crate::model::ThreadRunState::Completed,
                ..
            } if thread_id == tid => Some(()),
            _ => None,
        });
        assert!(server.handle.test_has_live_agy_client(&tid));
        while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
        server
            .handle
            .peer_shared
            .set_live_catalog_models(HarnessKind::Agy, vec!["gemini-3-pro".into()]);

        // Case 1 (Reused client thinking failure + direct teardown with async config_option_update):
        // Model switches `gemini-3-pro -> gemini-3-flash` (sending async config_option_update with
        // `gemini-3-flash-extra`), thinking `XHigh` fails -> reused client is torn down directly
        // with ZERO catalog events, ZERO shared catalog pollution, ZERO DB writes!
        let err_reused = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: Some(ThinkingLevel::XHigh),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("reused client thinking failure must fail")
        });
        assert_eq!(err_reused.status_code, 400);
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P1-R6-02({tag}/reused-fail)/R7: reused client must be directly torn down on failure"
        );
        assert_eq!(
            server.handle.test_agy_current_mode(&tid).as_deref(),
            Some("default"),
            "P1-R6-02({tag}/reused-fail)/R7: agy_current_modes must be restored to pre-request snapshot"
        );
        let mut leaked_reused = Vec::new();
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(200)) {
            if matches!(
                seq.event,
                CoreEvent::ModelsLoaded { .. }
                    | CoreEvent::ThinkingLevelsLoaded { .. }
                    | CoreEvent::ThreadConfigUpdated { .. }
                    | CoreEvent::SessionModeUpdated { .. }
                    | CoreEvent::NativeSessionUpdated { .. }
            ) {
                leaked_reused.push(format!("{:?}", seq.event));
            }
        }
        assert!(
            leaked_reused.is_empty(),
            "P1-R6-02({tag}/reused-fail): async config_option_update leaked during rollback: {leaked_reused:?}"
        );
        assert_eq!(
            server
                .handle
                .peer_shared
                .live_catalog_models(HarnessKind::Agy),
            vec!["gemini-3-pro".to_string()],
            "P1-R6-02({tag}/reused-fail): shared catalog must not be polluted"
        );
        let db = WorkbenchDb::open(&server.db_path).expect("open db");
        let meta_fail = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta_fail.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta_fail.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta_fail.permission_mode.as_deref(), Some("default"));

        // Case 2 (Combined update success with async config_option_update on BOTH model & thinking):
        // MUST emit EXACTLY ONE final `ModelsLoaded` & `ThinkingLevelsLoaded` (no duplicates, no
        // intermediate overwrite)!
        let ok = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("claude-sonnet-4-5".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: Some("plan".into()),
            })
            .await
            .expect("combined cross-family update must succeed")
        });
        assert_eq!(ok.model_id.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(ok.thinking_level, Some(ThinkingLevel::High));
        assert_eq!(ok.permission_mode.as_deref(), Some("plan"));

        let mut models_events = Vec::new();
        let mut thinking_events = Vec::new();
        let drain_until = Instant::now() + Duration::from_millis(350);
        while Instant::now() < drain_until {
            if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60)) {
                match seq.event {
                    CoreEvent::ModelsLoaded {
                        harness: HarnessKind::Agy,
                        models,
                    } => models_events.push(models),
                    CoreEvent::ThinkingLevelsLoaded {
                        harness: HarnessKind::Agy,
                        levels,
                    } => thinking_events.push(levels),
                    _ => {}
                }
            }
        }
        assert_eq!(
            models_events.len(),
            1,
            "P1-R6-02({tag}/success): expected EXACTLY 1 ModelsLoaded event despite async notifications: {models_events:?}"
        );
        assert_eq!(
            thinking_events.len(),
            1,
            "P1-R6-02({tag}/success): expected EXACTLY 1 ThinkingLevelsLoaded event despite async notifications: {thinking_events:?}"
        );
        let final_ids: Vec<String> = models_events[0].iter().map(|m| m.id.clone()).collect();
        assert_eq!(
            final_ids,
            vec![
                "gemini-3-pro".to_string(),
                "gemini-3-flash".to_string(),
                "claude-sonnet-4-5".to_string(),
                "claude-opus-4-6-dynamic".to_string()
            ]
        );
        assert_eq!(
            thinking_events[0],
            vec![
                ThinkingLevel::Medium,
                ThinkingLevel::High,
                ThinkingLevel::XHigh
            ]
        );

        // Case 3: Genuine out-of-band external `session/update(config_option_update)` AFTER the
        // combined update MUST still pass through normally!
        rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                message: "PUSH_EXTERNAL_CONFIG".into(),
                references: Vec::new(),
                annotations: Vec::new(),
                steer: false,
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
            })
            .await
            .expect("send prompt triggering external config_option_update");
        });
        let external_models = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Agy,
                models,
            } if models.iter().any(|m| m.id == "claude-external-pushed") => Some(models),
            _ => None,
        });
        assert!(
            external_models
                .iter()
                .any(|m| m.id == "claude-external-pushed"),
            "P1-R6-02({tag}): genuine external config_option_update must not be suppressed"
        );

        client.handle.shutdown_sync();
        server.handle.shutdown_sync();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r6_03_cold_resume_model_family_conflict_aborts_with_zero_side_effects() {
    let dir = wo211a_temp_dir("p1-r6-03-cold-resume-family-conflict");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let recorded_methods = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_ref = Arc::clone(&recorded_methods);
    let sess_seq = Arc::new(AtomicU64::new(1));

    // Mock whose `session/new` opens Gemini (for Turn 1 seeding), while cold-resume `session/load`
    // reports the persisted native session actually switched externally to Claude (`claude-sonnet-4-5`)!
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let recorded = Arc::clone(&recorded_ref);
        let seq = Arc::clone(&sess_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r6-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r6-03 s2c pipe");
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
            let make_opts = |m: &str| {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": m,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                            { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "medium",
                        "options": [
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                recorded.lock().unwrap().push(method.to_string());
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r6-03-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let active_sid = format!("agy-r6-03-sid-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts("gemini-3-pro")
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let active_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r6-03-sid-1")
                            .to_string();
                        // Cold resume reveals actual model is Claude (`Other` family), conflicting
                        // with SQLite's persisted Gemini family!
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": "claude-sonnet-4-5",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts("claude-sonnet-4-5")
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r6-03", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r6-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r6-03"), "sws-r6-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed gemini native session for r6-03".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create gemini agy thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    // Shut down live client so next combined update cold-resumes via `session/load`.
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    server
        .handle
        .test_set_agy_pending_mode_restore(&tid, Some("auto".into()));
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let orig_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    let orig_sid = orig_meta
        .native_session_id
        .clone()
        .expect("persisted native_session_id");
    let orig_epoch = query_native_epoch(&db, &tid);
    let orig_journal = query_journal_event_types(&db, &tid);

    // Test both explicit same-family model switch AND thinking+mode combined update (which carries
    // persisted Gemini `meta.model_id`): BOTH must abort cleanly with ZERO side effects!
    for req in [
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        },
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        },
    ] {
        recorded_methods.lock().unwrap().clear();
        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&req)
                .await
                .expect_err("cold-resume actual model family conflict MUST abort")
        });
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "config_update_failed");
        {
            let methods = recorded_methods.lock().unwrap();
            assert!(
                methods.iter().any(|m| m == "session/load"),
                "precondition: must have attempted cold-resume session/load: {methods:?}"
            );
            assert!(
                !methods.iter().any(|m| m == "session/set_mode" || m == "session/close"),
                "P1-R6-03: must abort before session/set_mode or session/close: {methods:?}"
            );
        }
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P1-R6-03: temporary cold-resumed client must be torn down"
        );
        let meta_after = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(
            meta_after.native_session_id.as_deref(),
            Some(orig_sid.as_str()),
            "P1-R6-03: native_session_id must remain 100% intact"
        );
        assert_eq!(meta_after.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta_after.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta_after.permission_mode.as_deref(), Some("default"));
        assert_eq!(
            query_native_epoch(&db, &tid),
            orig_epoch,
            "P1-R6-03: native_epoch must remain 100% untouched"
        );
        assert_eq!(
            server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
            Some("auto"),
            "P1-R6-03: agy_pending_mode_restore must remain 100% intact"
        );
        assert_eq!(
            query_journal_event_types(&db, &tid),
            orig_journal,
            "P1-R6-03: event_journal must have zero reset/bound entries added"
        );
        let mut leaked_events = Vec::new();
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(100)) {
            if matches!(
                seq.event,
                CoreEvent::NativeSessionUpdated { .. }
                    | CoreEvent::ThreadConfigUpdated { .. }
                    | CoreEvent::SessionModeUpdated { .. }
                    | CoreEvent::ModelsLoaded { .. }
                    | CoreEvent::ThinkingLevelsLoaded { .. }
                    | CoreEvent::AgyModesLoaded { .. }
            ) {
                leaked_events.push(format!("{:?}", seq.event));
            }
        }
        assert!(
            leaked_events.is_empty(),
            "P1-R6-03: zero side-effect events allowed on cold-resume family conflict: {leaked_events:?}"
        );
    }

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r6_04_reused_client_rollback_restores_thinking_or_tears_down_and_commits_db_atomically()
{
    let dir = wo211a_temp_dir("p1-r6-04-reused-rollback-atomic-db");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct ReusedMockState {
        current_mode: String,
        current_model: String,
        current_thought: String,
        reject_thought_rollback_to_medium: bool,
        calls: Vec<(String, String)>,
    }
    let state = Arc::new(Mutex::new(ReusedMockState {
        current_mode: "default".into(),
        current_model: "gemini-3-pro".into(),
        current_thought: "medium".into(),
        reject_thought_rollback_to_medium: false,
        calls: Vec::new(),
    }));
    let state_ref = Arc::clone(&state);
    let sess_seq = Arc::new(AtomicU64::new(1));

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let seq = Arc::clone(&sess_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r6-04 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r6-04 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let mut cur_model = "gemini-3-pro".to_string();
            let mut cur_thought = "medium".to_string();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let make_opts = |m: &str, t: &str| {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": m,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": t,
                        "options": [
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r6-04-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r6-04-sid-{n}");
                        let cur_mode = "default".to_string();
                        cur_model = "gemini-3-pro".to_string();
                        cur_thought = "medium".to_string();
                        {
                            let mut g = state.lock().unwrap();
                            g.current_mode = cur_mode.clone();
                            g.current_model = cur_model.clone();
                            g.current_thought = cur_thought.clone();
                        }
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": cur_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": cur_mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&cur_model, &cur_thought)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let cur_mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        {
                            let mut g = state.lock().unwrap();
                            g.current_mode = cur_mode.clone();
                            g.calls.push(("mode".into(), cur_mode));
                        }
                        send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                    }
                    "session/set_config_option" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let cfg = params["configId"].as_str().unwrap_or("").to_string();
                        let val = params["value"].as_str().unwrap_or("").to_string();
                        let reject_rollback = state.lock().unwrap().reject_thought_rollback_to_medium;
                        if cfg == "thought_level" && val == "medium" && reject_rollback {
                            state
                                .lock()
                                .unwrap()
                                .calls
                                .push(("thought_level:rollback_rejected".into(), val));
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32005, "message": "mock refused thought_level rollback" }
                                }),
                            );
                        } else {
                            if cfg == "model" {
                                cur_model = val.clone();
                            } else if cfg == "thought_level" {
                                cur_thought = val.clone();
                            }
                            {
                                let mut g = state.lock().unwrap();
                                g.current_model = cur_model.clone();
                                g.current_thought = cur_thought.clone();
                                g.calls.push((cfg, val));
                            }
                            let opts = make_opts(&cur_model, &cur_thought);
                            // Also emit real async config_option_update to prove rollback RPCs
                            // never leak catalog/DB updates either!
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "config_option_update",
                                            "configOptions": opts
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": opts }
                                }),
                            );
                        }
                    }
                    "session/prompt" => {
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r6-04", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r6-04", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r6-04"), "sws-r6-04");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed reused live client for r6-04".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create agy thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    assert!(server.handle.test_has_live_agy_client(&tid));
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let orig_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    let orig_sid = orig_meta
        .native_session_id
        .clone()
        .expect("bound native_session_id");

    let orig_opts = server
        .handle
        .test_agy_config_options(&tid)
        .expect("precondition: live client holds original agy_config_options");

    // Inject SQLite write failure on `permission_mode` AFTER `model_id`/`thinking_level` UPDATE
    // runs in the same IMMEDIATE transaction -> proves atomic rollback of ALL SQLite fields!
    db.conn()
        .execute_batch(&format!(
            "CREATE TRIGGER wo211a_r6_04_fail_permission_mode
             BEFORE UPDATE OF permission_mode ON threads
             WHEN NEW.id = '{tid}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected permission_mode atomic tx failure');
             END;"
        ))
        .expect("install permission_mode failure trigger");

    // Part A: Reused client combined `{ model_id, thinking_level, permission_mode }` hits SQLite
    // error -> MUST directly tear down the reused client WITHOUT sending compensating RPCs,
    // restore pre-request memory snapshot (`agy_current_modes` + `agy_config_options`), and
    // roll back ALL SQLite fields atomically!
    state.lock().unwrap().calls.clear();
    let err_a = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("SQLite failure on permission_mode must fail and atomically roll back")
    });
    assert_eq!(err_a.status_code, 500);
    assert_eq!(err_a.code, "store_error");
    assert!(
        err_a
            .message
            .contains("injected permission_mode atomic tx failure"),
        "unexpected error: {}",
        err_a.message
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R6-04(A)/R7: reused client MUST be directly torn down after live RPC + SQLite failure"
    );
    {
        let g = state.lock().unwrap();
        assert_eq!(
            g.calls,
            vec![
                ("mode".to_string(), "plan".to_string()),
                ("model".to_string(), "gemini-3-flash".to_string()),
                ("thought_level".to_string(), "high".to_string()),
            ],
            "P1-R6-04(A)/R7: ZERO compensating rollback RPCs may be sent"
        );
    }
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default"),
        "P1-R6-04(A)/R7: agy_current_modes must be restored to pre-request snapshot"
    );
    assert_eq!(
        server.handle.test_agy_config_options(&tid),
        Some(orig_opts),
        "P1-R6-04(A)/R7: agy_config_options must be restored to pre-request snapshot"
    );
    let meta_a = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_a.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_a.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_a.permission_mode.as_deref(), Some("default"));
    assert_eq!(meta_a.native_session_id.as_deref(), Some(orig_sid.as_str()));
    let mut leaked_a = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        if matches!(
            seq.event,
            CoreEvent::ThreadConfigUpdated { .. }
                | CoreEvent::SessionModeUpdated { .. }
                | CoreEvent::ModelsLoaded { .. }
                | CoreEvent::ThinkingLevelsLoaded { .. }
        ) {
            leaked_a.push(format!("{:?}", seq.event));
        }
    }
    assert!(
        leaked_a.is_empty(),
        "P1-R6-04(A): zero leaked events allowed after atomic rollback: {leaked_a:?}"
    );

    // Part B: Drop the SQLite failure trigger and retry — proves cold-resume cleanly recovers
    // from SQLite and commits all fields atomically on the fresh session!
    db.conn()
        .execute_batch("DROP TRIGGER wo211a_r6_04_fail_permission_mode;")
        .expect("drop failure trigger");
    let ok_b = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("retry after dropping SQLite trigger must succeed")
    });
    assert_eq!(ok_b.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(ok_b.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(ok_b.permission_mode.as_deref(), Some("plan"));
    assert!(server.handle.test_has_live_agy_client(&tid));
    let meta_b = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_b.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta_b.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(meta_b.permission_mode.as_deref(), Some("plan"));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r7_03_r7_04_p2_r7_01_reused_client_direct_teardown_and_snapshot_preservation() {
    let dir = wo211a_temp_dir("p1-r7-03-04-p2-01-direct-teardown-snapshot");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ModelSwitchBehavior {
        /// P1-R7-03: switching to `gemini-3-flash` implicitly changes `thought_level` to `high`.
        ImplicitThoughtChange,
        /// P1-R7-04(a): ACP switches to an unrequested third model `gemini-c`.
        DriftToGeminiC,
        /// P1-R7-04(b): ACP omits the `model` field from returned `configOptions`.
        OmitModelOption,
    }

    struct R7MockState {
        behavior: ModelSwitchBehavior,
        calls: Vec<(String, String)>,
    }

    let state = Arc::new(Mutex::new(R7MockState {
        behavior: ModelSwitchBehavior::ImplicitThoughtChange,
        calls: Vec::new(),
    }));
    let state_ref = Arc::clone(&state);
    let sess_seq = Arc::new(AtomicU64::new(1));

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let seq = Arc::clone(&sess_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r7-teardown c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r7-teardown s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut cur_model = "gemini-3-pro".to_string();
            let mut cur_thought = "medium".to_string();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let make_opts = |m: &str, t: &str, include_model: bool| {
                let mut arr = Vec::new();
                if include_model {
                    arr.push(json!({
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": m,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                            { "value": "gemini-c", "name": "Gemini C" }
                        ]
                    }));
                }
                arr.push(json!({
                    "id": "thought_level",
                    "name": "Thought Level",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": t,
                    "options": [
                        { "value": "medium", "name": "Medium" },
                        { "value": "high", "name": "High" }
                    ]
                }));
                serde_json::Value::Array(arr)
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r7-teardown-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" | "session/load" => {
                        let active_sid = params
                            .get("sessionId")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                let n = seq.fetch_add(1, Ordering::SeqCst);
                                format!("agy-r7-teardown-sid-{n}")
                            });
                        cur_model = "gemini-3-pro".to_string();
                        cur_thought = "medium".to_string();
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": cur_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "gemini-c", "name": "Gemini C" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&cur_model, &cur_thought, true)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        state.lock().unwrap().calls.push(("mode".into(), mode));
                        send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("").to_string();
                        let val = params["value"].as_str().unwrap_or("").to_string();
                        let behavior = {
                            let mut g = state.lock().unwrap();
                            g.calls.push((cfg.clone(), val.clone()));
                            g.behavior
                        };
                        let mut include_model = true;
                        if cfg == "model" {
                            match behavior {
                                ModelSwitchBehavior::ImplicitThoughtChange => {
                                    cur_model = val;
                                    // Model switch implicitly alters thought_level to `high`!
                                    cur_thought = "high".to_string();
                                }
                                ModelSwitchBehavior::DriftToGeminiC => {
                                    cur_model = "gemini-c".to_string();
                                }
                                ModelSwitchBehavior::OmitModelOption => {
                                    cur_model = val;
                                    include_model = false;
                                }
                            }
                        } else if cfg == "thought_level" {
                            cur_thought = val;
                        }
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "configOptions": make_opts(&cur_model, &cur_thought, include_model)
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r7-teardown", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r7-teardown", None);
    mutually_pair(&server, &client);
    let (_, sws_id) =
        open_shared_workspace(&server, &dir.join("ws-r7-teardown"), "sws-r7-teardown");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let spawn_seeded_live_thread = |label: &str| -> String {
        let tid = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            let created = rpc
                .create_thread(&RemoteCreateThreadParams {
                    shared_workspace_id: sws_id.clone(),
                    harness: HarnessKind::Agy,
                    model_id: Some("gemini-3-pro".into()),
                    thinking_level: Some(ThinkingLevel::Medium),
                    first_prompt: format!("seed live thread {label}"),
                    client_op_id: None,
                    references: Vec::new(),
                    annotations: Vec::new(),
                    creation_intent: Some("interactive".into()),
                    image_attachments: Vec::new(),
                    file_attachments: Vec::new(),
                    permission_mode: Some("default".into()),
                })
                .await
                .expect("create seeded thread");
            created.thread_id
        });
        recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ThreadStateUpdated {
                thread_id,
                state: crate::model::ThreadRunState::Completed,
                ..
            } if thread_id == tid => Some(()),
            _ => None,
        });
        assert!(server.handle.test_has_live_agy_client(&tid));
        while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
        tid
    };

    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // 1. P1-R7-03: Model switch implicitly changes thinking_level (`medium -> high`) and then
    //    SQLite fails -> directly tear down reused client (ZERO compensating RPCs!) and restore
    //    original memory snapshot + SQLite state.
    {
        state.lock().unwrap().behavior = ModelSwitchBehavior::ImplicitThoughtChange;
        let tid = spawn_seeded_live_thread("r7-03");
        let orig_opts = server
            .handle
            .test_agy_config_options(&tid)
            .expect("orig agy_config_options");
        db.conn()
            .execute_batch(&format!(
                "CREATE TRIGGER wo211a_r7_03_fail_model
                 BEFORE UPDATE OF model_id ON threads
                 WHEN NEW.id = '{tid}'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected r7-03 model db failure');
                 END;"
            ))
            .expect("install r7-03 trigger");
        state.lock().unwrap().calls.clear();

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: Some(ThinkingLevel::High),
                permission_mode: None,
            })
            .await
            .expect_err("r7-03 DB failure must return error")
        });
        assert_eq!(err.status_code, 500);
        assert_eq!(err.code, "store_error");
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P1-R7-03: reused client MUST be torn down directly after live model switch + DB failure"
        );
        assert_eq!(
            state.lock().unwrap().calls,
            vec![("model".to_string(), "gemini-3-flash".to_string())],
            "P1-R7-03: ZERO compensating RPCs allowed (no broken thinking/model rollback)"
        );
        assert_eq!(
            server.handle.test_agy_config_options(&tid),
            Some(orig_opts),
            "P1-R7-03: agy_config_options must be restored to original pre-request snapshot"
        );
        assert_eq!(
            server.handle.test_agy_current_mode(&tid).as_deref(),
            Some("default")
        );
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
        assert_eq!(meta.permission_mode.as_deref(), Some("default"));
    }

    // 2. P1-R7-04(a): Model confirmation fails because ACP switched to unrequested `gemini-c` ->
    //    directly tear down reused client (never leave client stuck on `gemini-c`!), restore
    //    original snapshot, ZERO compensating RPCs, ZERO leaked events!
    {
        state.lock().unwrap().behavior = ModelSwitchBehavior::DriftToGeminiC;
        let tid = spawn_seeded_live_thread("r7-04a");
        let orig_opts = server
            .handle
            .test_agy_config_options(&tid)
            .expect("orig agy_config_options");
        state.lock().unwrap().calls.clear();

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: None,
                permission_mode: None,
            })
            .await
            .expect_err("r7-04a gemini-c mismatch must fail")
        });
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "config_update_failed");
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P1-R7-04(a): reused client MUST be torn down immediately instead of staying on gemini-c"
        );
        assert_eq!(
            state.lock().unwrap().calls,
            vec![("model".to_string(), "gemini-3-flash".to_string())],
            "P1-R7-04(a): ZERO compensating RPCs allowed"
        );
        assert_eq!(
            server.handle.test_agy_config_options(&tid),
            Some(orig_opts),
            "P1-R7-04(a): agy_config_options must be restored to original pre-request snapshot"
        );
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
    }

    // 3. P1-R7-04(b): Model confirmation fails because ACP omitted `model` option from returned
    //    `configOptions` -> directly tear down reused client, restore original snapshot!
    {
        state.lock().unwrap().behavior = ModelSwitchBehavior::OmitModelOption;
        let tid = spawn_seeded_live_thread("r7-04b");
        let orig_opts = server
            .handle
            .test_agy_config_options(&tid)
            .expect("orig agy_config_options");
        state.lock().unwrap().calls.clear();

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: Some("gemini-3-flash".into()),
                thinking_level: None,
                permission_mode: None,
            })
            .await
            .expect_err("r7-04b omitted model field must fail strict confirmation")
        });
        assert_eq!(err.status_code, 400);
        assert_eq!(err.code, "config_update_failed");
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P1-R7-04(b): reused client MUST be torn down when returned configOptions omits model"
        );
        assert_eq!(
            state.lock().unwrap().calls,
            vec![("model".to_string(), "gemini-3-flash".to_string())],
            "P1-R7-04(b): ZERO compensating RPCs allowed"
        );
        assert_eq!(
            server.handle.test_agy_config_options(&tid),
            Some(orig_opts),
            "P1-R7-04(b): agy_config_options must be restored to original pre-request snapshot"
        );
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
    }

    // 4. P2-R7-01: Mode-only switch (`will_update_config == false`) on reused client hits SQLite
    //    failure -> directly tear down client AND preserve original `agy_config_options` catalog
    //    snapshot (NEVER clear it to `None`!).
    {
        let tid = spawn_seeded_live_thread("p2-r7-01");
        let orig_opts = server
            .handle
            .test_agy_config_options(&tid)
            .expect("precondition: reused client holds original agy_config_options");
        assert!(!orig_opts.is_empty());
        db.conn()
            .execute_batch(&format!(
                "CREATE TRIGGER wo211a_p2_r7_01_fail_mode
                 BEFORE UPDATE OF permission_mode ON threads
                 WHEN NEW.id = '{tid}'
                 BEGIN
                     SELECT RAISE(ABORT, 'injected p2-r7-01 mode db failure');
                 END;"
            ))
            .expect("install p2-r7-01 trigger");
        state.lock().unwrap().calls.clear();

        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                model_id: None,
                thinking_level: None,
                permission_mode: Some("plan".into()),
            })
            .await
            .expect_err("mode-only switch DB failure must fail")
        });
        assert_eq!(err.status_code, 500);
        assert_eq!(err.code, "store_error");
        assert!(
            !server.handle.test_has_live_agy_client(&tid),
            "P2-R7-01: reused client must be directly torn down after mode RPC + DB failure"
        );
        assert_eq!(
            state.lock().unwrap().calls,
            vec![("mode".to_string(), "plan".to_string())],
            "P2-R7-01: ZERO compensating RPCs allowed"
        );
        assert_eq!(
            server.handle.test_agy_current_mode(&tid).as_deref(),
            Some("default"),
            "P2-R7-01: agy_current_modes must remain 'default'"
        );
        assert_eq!(
            server.handle.test_agy_config_options(&tid),
            Some(orig_opts),
            "P2-R7-01: mode-only DB failure MUST preserve original agy_config_options snapshot instead of clearing it"
        );
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.permission_mode.as_deref(), Some("default"));
    }

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r7_01_r7_02_interleaved_late_notifications_historical_revert_and_mode_suppression() {
    let dir = wo211a_temp_dir("p1-r7-01-02-suppression-idempotency");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let sess_seq = Arc::new(AtomicU64::new(1));
    let persisted_sessions: Arc<
        Mutex<std::collections::HashMap<String, (String, String, String)>>,
    > = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let seq = Arc::clone(&sess_seq);
        let persisted = Arc::clone(&persisted_sessions);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r7-01-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r7-01-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut active_sid = String::new();
            let mut cur_model = "gemini-3-pro".to_string();
            let mut cur_thought = "medium".to_string();
            let mut cur_mode = "default".to_string();
            let mut pending_a_notif: Option<serde_json::Value> = None;
            let mut pending_mode_notif: Option<serde_json::Value> = None;
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let make_opts = |m: &str, t: &str| {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": m,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": t,
                        "options": [
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" },
                            { "value": "xhigh", "name": "XHigh" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r7-01-02-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" | "session/load" => {
                        active_sid = params
                            .get("sessionId")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                let n = seq.fetch_add(1, Ordering::SeqCst);
                                format!("agy-r7-01-02-sid-{n}")
                            });
                        if method == "session/load"
                            && let Some((m, t, mode)) =
                                persisted.lock().unwrap().get(&active_sid).cloned()
                        {
                            cur_model = m;
                            cur_thought = t;
                            cur_mode = mode;
                        } else {
                            cur_model = "gemini-3-pro".to_string();
                            cur_thought = "medium".to_string();
                            cur_mode = "default".to_string();
                            persisted.lock().unwrap().insert(
                                active_sid.clone(),
                                (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": cur_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": cur_mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" },
                                            { "id": "auto", "name": "Auto" }
                                        ]
                                    },
                                    "configOptions": make_opts(&cur_model, &cur_thought)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        cur_mode = mode.clone();
                        persisted.lock().unwrap().insert(
                            sid.clone(),
                            (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                        );
                        let mode_notif = json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": sid,
                                "update": {
                                    "sessionUpdate": "current_mode_update",
                                    "currentModeId": mode
                                }
                            }
                        });
                        if mode == "auto" {
                            // Part 3: immediately send real `current_mode_update("auto")` BEFORE
                            // response so we prove the suppression guard blocks it completely when
                            // the subsequent thinking_level RPC fails!
                            send(&shared_writer, mode_notif);
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                            );
                        } else {
                            // Part 1: reply first, defer mode notification to interleave later.
                            pending_mode_notif = Some(mode_notif);
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                            );
                        }
                    }
                    "session/set_config_option" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        if cfg == "thought_level" && val == "xhigh" {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32002, "message": "mock rejected xhigh" }
                                }),
                            );
                        } else if cfg == "model" {
                            // RPC A: send response FIRST, hold A's late notification until RPC B!
                            cur_model = val.to_string();
                            persisted.lock().unwrap().insert(
                                sid.clone(),
                                (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                            );
                            let opts_a = make_opts(&cur_model, &cur_thought);
                            pending_a_notif = Some(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts_a
                                    }
                                }
                            }));
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": opts_a }
                                }),
                            );
                        } else if cfg == "thought_level" {
                            // RPC B starts: NOW deliver RPC A's late notification (while guard is
                            // still held!), then reply to RPC B, and deliver RPC B's late
                            // `config_option_update` + late `current_mode_update` AFTER guard
                            // release (120ms later) so idempotency in `handle_agy_event` is tested!
                            if let Some(a_notif) = pending_a_notif.take() {
                                send(&shared_writer, a_notif);
                            }
                            cur_thought = val.to_string();
                            persisted.lock().unwrap().insert(
                                sid.clone(),
                                (cur_model.clone(), cur_thought.clone(), cur_mode.clone()),
                            );
                            let opts_b = make_opts(&cur_model, &cur_thought);
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": opts_b }
                                }),
                            );
                            let late_mode = pending_mode_notif.take();
                            let late_b_notif = json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts_b
                                    }
                                }
                            });
                            let writer_clone = Arc::clone(&shared_writer);
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(120));
                                let send_late = |val: serde_json::Value| {
                                    let s = serde_json::to_string(&val).unwrap();
                                    let mut w = writer_clone.lock().unwrap();
                                    let _ = w.write_all(s.as_bytes());
                                    let _ = w.write_all(b"\n");
                                    let _ = w.flush();
                                };
                                send_late(late_b_notif);
                                if let Some(m_notif) = late_mode {
                                    send_late(m_notif);
                                }
                            });
                        }
                    }
                    "session/prompt" => {
                        let text = params["prompt"]
                            .as_array()
                            .and_then(|arr| arr.first())
                            .and_then(|p| p["text"].as_str())
                            .unwrap_or("");
                        if text.contains("EXTERNAL_REVERT_TO_RPC_A") {
                            // Genuine external revert back to RPC A's historical intermediate value!
                            cur_model = "gemini-3-flash".to_string();
                            cur_thought = "medium".to_string();
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": active_sid,
                                        "update": {
                                            "sessionUpdate": "config_option_update",
                                            "configOptions": make_opts(&cur_model, &cur_thought)
                                        }
                                    }
                                }),
                            );
                        } else if text.contains("EXTERNAL_REVERT_TO_ORIG") {
                            // Genuine external revert back to original pre-update config AND mode!
                            cur_model = "gemini-3-pro".to_string();
                            cur_thought = "medium".to_string();
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": active_sid,
                                        "update": {
                                            "sessionUpdate": "config_option_update",
                                            "configOptions": make_opts(&cur_model, &cur_thought)
                                        }
                                    }
                                }),
                            );
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": active_sid,
                                        "update": {
                                            "sessionUpdate": "current_mode_update",
                                            "currentModeId": "default"
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r7-01-02", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r7-01-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r7-01-02"), "sws-r7-01-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed live thread for r7-01-02".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create seeded thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    assert!(server.handle.test_has_live_agy_client(&tid));
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // Part 1: Interleaved RPC A/B late notifications (A response -> B starts -> A notif during
    // guard -> B response -> guard releases -> B late config + mode notifs arrive 120ms later).
    // MUST emit EXACTLY 1 ModelsLoaded, 1 ThinkingLevelsLoaded, 1 SessionModeUpdated, 1 ThreadConfigUpdated,
    // and ZERO `agy.mode.updated` duplicate journal entries!
    let ok = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("interleaved combined update must succeed")
    });
    assert_eq!(ok.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(ok.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(ok.permission_mode.as_deref(), Some("plan"));

    let mut models_count = 0usize;
    let mut thinking_count = 0usize;
    let mut mode_events = Vec::new();
    let mut config_events = Vec::new();
    let drain_until = Instant::now() + Duration::from_millis(450);
    while Instant::now() < drain_until {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60)) {
            match seq.event {
                CoreEvent::ModelsLoaded {
                    harness: HarnessKind::Agy,
                    ..
                } => models_count += 1,
                CoreEvent::ThinkingLevelsLoaded {
                    harness: HarnessKind::Agy,
                    ..
                } => thinking_count += 1,
                CoreEvent::SessionModeUpdated {
                    thread_id, mode_id, ..
                } if thread_id == tid => mode_events.push(mode_id),
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid => config_events.push((model_id, thinking_level)),
                _ => {}
            }
        }
    }
    assert_eq!(
        models_count, 1,
        "P1-R7-01/02: late interleaved notifications must not duplicate ModelsLoaded"
    );
    assert_eq!(
        thinking_count, 1,
        "P1-R7-01/02: late interleaved notifications must not duplicate ThinkingLevelsLoaded"
    );
    assert_eq!(
        mode_events,
        vec!["plan".to_string()],
        "P1-R7-01/02: late ModeUpdate identical to committed mode must be idempotent"
    );
    assert_eq!(
        config_events,
        vec![(Some("gemini-3-flash".to_string()), Some(ThinkingLevel::High))],
        "P1-R7-01/02: A's late notification must not overwrite committed (gemini-3-flash, High)"
    );
    assert!(
        !query_journal_event_types(&db, &tid)
            .iter()
            .any(|t| t == "agy.mode.updated"),
        "P1-R7-02: idempotent trailing ModeUpdate must NOT write duplicate agy.mode.updated journal"
    );

    // Part 2a (P1-R7-01): Immediately after success (well within the removed 5s echo window!),
    // genuine external notification switches back to RPC A's historical intermediate value
    // `(gemini-3-flash, medium)` -> MUST apply immediately (NEVER swallowed!).
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "EXTERNAL_REVERT_TO_RPC_A".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            steer: false,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("send external revert to RPC A value");
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadConfigUpdated {
            thread_id,
            model_id,
            thinking_level,
        } if thread_id == tid
            && model_id.as_deref() == Some("gemini-3-flash")
            && thinking_level == Some(ThinkingLevel::Medium) =>
        {
            Some(())
        }
        _ => None,
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    let meta_revert_a = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_revert_a.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta_revert_a.thinking_level, Some(ThinkingLevel::Medium));

    // Part 2b (P1-R7-01): Immediately switch back via genuine external notifications to the
    // original pre-update state `(gemini-3-pro, medium, default)` -> BOTH config & mode apply!
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "EXTERNAL_REVERT_TO_ORIG".into(),
            references: Vec::new(),
            annotations: Vec::new(),
            steer: false,
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("send external revert to original value");
    });
    let mut saw_orig_cfg = false;
    let mut saw_orig_mode = false;
    let mut saw_completed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_orig_cfg && saw_orig_mode && saw_completed) {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid
                    && model_id.as_deref() == Some("gemini-3-pro")
                    && thinking_level == Some(ThinkingLevel::Medium) =>
                {
                    saw_orig_cfg = true;
                }
                CoreEvent::SessionModeUpdated { thread_id, mode_id }
                    if thread_id == tid && mode_id == "default" =>
                {
                    saw_orig_mode = true;
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: crate::model::ThreadRunState::Completed,
                    ..
                } if thread_id == tid => {
                    saw_completed = true;
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_orig_cfg && saw_orig_mode && saw_completed,
        "P1-R7-01: genuine external revert to original config+mode must not be swallowed (cfg={saw_orig_cfg}, mode={saw_orig_mode}, completed={saw_completed})"
    );
    let meta_orig = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_orig.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_orig.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_orig.permission_mode.as_deref(), Some("default"));
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    // Part 3 (P1-R7-02): `session/set_mode("auto")` emits a REAL `current_mode_update("auto")`
    // notification, then `thought_level = XHigh` fails -> MUST suppress `current_mode_update`,
    // emit ZERO fake `SessionModeUpdated` / catalog / config events, write ZERO DB / journal
    // entries, tear down the reused client, and preserve pre-request memory snapshot!
    let journal_before_fail = query_journal_event_types(&db, &tid);
    let orig_opts_part3 = server
        .handle
        .test_agy_config_options(&tid)
        .expect("precondition: agy_config_options present");
    let fail_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::XHigh),
            permission_mode: Some("auto".into()),
        })
        .await
        .expect_err("thinking_level XHigh failure after set_mode must fail")
    });
    assert_eq!(fail_err.status_code, 400);
    assert_eq!(fail_err.code, "config_update_failed");
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R7-02: reused client must be torn down when thinking_level fails after set_mode"
    );
    let mut leaked_part3 = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(200)) {
        if matches!(
            seq.event,
            CoreEvent::SessionModeUpdated { .. }
                | CoreEvent::ThreadConfigUpdated { .. }
                | CoreEvent::ModelsLoaded { .. }
                | CoreEvent::ThinkingLevelsLoaded { .. }
                | CoreEvent::NativeSessionUpdated { .. }
        ) {
            leaked_part3.push(format!("{:?}", seq.event));
        }
    }
    assert!(
        leaked_part3.is_empty(),
        "P1-R7-02: current_mode_update during failed update MUST NOT leak fake success events: {leaked_part3:?}"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid),
        journal_before_fail,
        "P1-R7-02: failed update with current_mode_update MUST NOT write journal entries"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default"),
        "P1-R7-02: agy_current_modes must remain 'default'"
    );
    assert_eq!(
        server.handle.test_agy_config_options(&tid),
        Some(orig_opts_part3),
        "P1-R7-02: agy_config_options must remain restored to original snapshot"
    );
    let meta_after_part3 = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_after_part3.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_part3.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(
        meta_after_part3.permission_mode.as_deref(),
        Some("default"),
        "P1-R7-02: SQLite permission_mode must NOT be overwritten by suppressed current_mode_update"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r7_05_omitted_permission_mode_cross_family_uses_single_atomic_sqlite_tx() {
    let dir = wo211a_temp_dir("p1-r7-05-omitted-mode-cross-family-atomic-tx");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let closed_sids = Arc::new(Mutex::new(Vec::<String>::new()));
    let closed_ref = Arc::clone(&closed_sids);
    let sess_seq = Arc::new(AtomicU64::new(1));

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let closed = Arc::clone(&closed_ref);
        let seq = Arc::clone(&sess_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r7-05 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r7-05 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r7-05-mock", "version": "1.7.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r7-05-sid-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": [
                                        {
                                            "id": "model",
                                            "name": "Model",
                                            "category": "model",
                                            "type": "select",
                                            "currentValue": "gemini-3-pro",
                                            "options": [
                                                { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "value": "claude-sonnet-4-5", "name": "Claude Sonnet 4.5" }
                                            ]
                                        },
                                        {
                                            "id": "thought_level",
                                            "name": "Thought Level",
                                            "category": "thought_level",
                                            "type": "select",
                                            "currentValue": "medium",
                                            "options": [
                                                { "value": "medium", "name": "Medium" },
                                                { "value": "high", "name": "High" }
                                            ]
                                        }
                                    ]
                                }
                            }),
                        );
                    }
                    "session/close" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        closed.lock().unwrap().push(sid);
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                    "session/prompt" => {
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r7-05", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r7-05", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r7-05"), "sws-r7-05");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // Part A: HOT live Gemini client + omitted `permission_mode: None` cross-family update
    // (`gemini-3-pro -> claude-sonnet-4-5` + `High`) with injected SQLite failure ->
    // old Gemini client MUST remain alive, SID/epoch/DB/journal 100% untouched, ZERO
    // `NativeSessionUpdated(None)` or `ThreadConfigUpdated` events!
    let tid_hot = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed hot gemini client for r7-05".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create hot gemini thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid_hot => Some(()),
        _ => None,
    });
    assert!(server.handle.test_has_live_agy_client(&tid_hot));
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    let orig_meta_hot = db
        .get_thread_metadata(&tid_hot, unix_epoch_ms())
        .unwrap()
        .unwrap();
    let orig_sid_hot = orig_meta_hot
        .native_session_id
        .clone()
        .expect("bound hot native_session_id");
    let orig_epoch_hot = query_native_epoch(&db, &tid_hot);
    let orig_journal_hot = query_journal_event_types(&db, &tid_hot);

    // Trigger fails on `threads.model_id` AFTER `thread_context_states` epoch advance runs inside
    // the same IMMEDIATE transaction -> proves full atomic rollback of epoch + config + SID!
    db.conn()
        .execute_batch(&format!(
            "CREATE TRIGGER wo211a_r7_05_fail_hot_model
             BEFORE UPDATE OF model_id ON threads
             WHEN NEW.id = '{tid_hot}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected r7-05 hot atomic tx failure');
             END;"
        ))
        .expect("install hot failure trigger");
    closed_sids.lock().unwrap().clear();

    let err_hot = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid_hot.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("r7-05 hot SQLite failure must fail atomically")
    });
    assert_eq!(err_hot.status_code, 500);
    assert_eq!(err_hot.code, "store_error");
    assert!(
        server.handle.test_has_live_agy_client(&tid_hot),
        "P1-R7-05(hot): old Gemini client MUST remain alive when SQLite commit fails"
    );
    assert_eq!(
        server.handle.test_agy_session_id(&tid_hot).as_deref(),
        Some(orig_sid_hot.as_str()),
        "P1-R7-05(hot): live session ID must remain bound to old Gemini session"
    );
    assert!(
        closed_sids.lock().unwrap().is_empty(),
        "P1-R7-05(hot): must NOT send session/close before SQLite commit succeeds"
    );
    let meta_hot_fail = db
        .get_thread_metadata(&tid_hot, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_hot_fail.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_hot_fail.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_hot_fail.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        meta_hot_fail.native_session_id.as_deref(),
        Some(orig_sid_hot.as_str())
    );
    assert_eq!(
        query_native_epoch(&db, &tid_hot),
        orig_epoch_hot,
        "P1-R7-05(hot): native_epoch must remain unchanged after atomic tx rollback"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid_hot),
        orig_journal_hot,
        "P1-R7-05(hot): event_journal must have ZERO drift on SQLite failure"
    );
    let mut leaked_hot = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        if matches!(
            seq.event,
            CoreEvent::NativeSessionUpdated { .. }
                | CoreEvent::ThreadConfigUpdated { .. }
                | CoreEvent::SessionModeUpdated { .. }
        ) {
            leaked_hot.push(format!("{:?}", seq.event));
        }
    }
    assert!(
        leaked_hot.is_empty(),
        "P1-R7-05(hot): ZERO NativeSessionUpdated(None) / ThreadConfigUpdated events allowed on failure: {leaked_hot:?}"
    );

    // Clear SQLite failure and retry -> MUST commit atomically and reset old-family client!
    db.conn()
        .execute_batch("DROP TRIGGER wo211a_r7_05_fail_hot_model;")
        .expect("drop hot trigger");
    let ok_hot = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid_hot.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("r7-05 hot retry after clearing DB failure must succeed")
    });
    assert_eq!(ok_hot.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(ok_hot.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(ok_hot.permission_mode.as_deref(), Some("default"));
    assert!(
        !server.handle.test_has_live_agy_client(&tid_hot),
        "P1-R7-05(hot/retry): old Gemini client must be shut down after atomic commit"
    );
    assert!(
        closed_sids.lock().unwrap().iter().any(|s| s == &orig_sid_hot),
        "P1-R7-05(hot/retry): old Gemini session should receive session/close after commit"
    );
    let meta_hot_ok = db
        .get_thread_metadata(&tid_hot, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_hot_ok.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(meta_hot_ok.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(
        meta_hot_ok.native_session_id, None,
        "P1-R7-05(hot/retry): threads.native_session_id must be cleared to NULL in atomic tx"
    );
    assert_eq!(
        query_native_epoch(&db, &tid_hot),
        orig_epoch_hot + 1,
        "P1-R7-05(hot/retry): native_epoch must advance by 1"
    );
    assert!(
        query_journal_event_types(&db, &tid_hot)
            .iter()
            .any(|t| t == "agy.session.model_family_reset"),
        "P1-R7-05(hot/retry): agy.session.model_family_reset journal must be written post-commit"
    );
    let mut saw_native_reset = false;
    let mut saw_config_updated = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !(saw_native_reset && saw_config_updated) {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::NativeSessionUpdated {
                    thread_id,
                    native_session_id: None,
                } if thread_id == tid_hot => saw_native_reset = true,
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid_hot
                    && model_id.as_deref() == Some("claude-sonnet-4-5")
                    && thinking_level == Some(ThinkingLevel::High) =>
                {
                    saw_config_updated = true;
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_native_reset && saw_config_updated,
        "P1-R7-05(hot/retry): expected NativeSessionUpdated(None) + ThreadConfigUpdated (reset={saw_native_reset}, cfg={saw_config_updated})"
    );

    // Part B: COLD persisted Gemini session (no live client) + omitted `permission_mode: None`
    // cross-family update with SQLite failure on the final `native_session_id = NULL` UPDATE ->
    // proves epoch + model_id/thinking_level + native_session_id ALL share ONE atomic tx!
    let tid_cold = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed cold gemini thread for r7-05".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create cold gemini thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid_cold => Some(()),
        _ => None,
    });
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid_cold);
    assert!(!server.handle.test_has_live_agy_client(&tid_cold));
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    let orig_meta_cold = db
        .get_thread_metadata(&tid_cold, unix_epoch_ms())
        .unwrap()
        .unwrap();
    let orig_sid_cold = orig_meta_cold
        .native_session_id
        .clone()
        .expect("bound cold native_session_id");
    let orig_epoch_cold = query_native_epoch(&db, &tid_cold);
    let orig_journal_cold = query_journal_event_types(&db, &tid_cold);

    db.conn()
        .execute_batch(&format!(
            "CREATE TRIGGER wo211a_r7_05_fail_cold_sid
             BEFORE UPDATE OF native_session_id ON threads
             WHEN NEW.id = '{tid_cold}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected r7-05 cold sid atomic tx failure');
             END;"
        ))
        .expect("install cold sid failure trigger");

    let err_cold = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid_cold.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("r7-05 cold SQLite failure must roll back atomically")
    });
    assert_eq!(err_cold.status_code, 500);
    assert_eq!(err_cold.code, "store_error");
    let meta_cold_fail = db
        .get_thread_metadata(&tid_cold, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_cold_fail.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_cold_fail.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(
        meta_cold_fail.native_session_id.as_deref(),
        Some(orig_sid_cold.as_str())
    );
    assert_eq!(query_native_epoch(&db, &tid_cold), orig_epoch_cold);
    assert_eq!(query_journal_event_types(&db, &tid_cold), orig_journal_cold);

    db.conn()
        .execute_batch("DROP TRIGGER wo211a_r7_05_fail_cold_sid;")
        .expect("drop cold sid trigger");
    let ok_cold = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid_cold.clone(),
            model_id: Some("claude-sonnet-4-5".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("r7-05 cold retry must succeed atomically")
    });
    assert_eq!(ok_cold.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(ok_cold.thinking_level, Some(ThinkingLevel::High));
    let meta_cold_ok = db
        .get_thread_metadata(&tid_cold, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_cold_ok.model_id.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(meta_cold_ok.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(meta_cold_ok.native_session_id, None);
    assert_eq!(query_native_epoch(&db, &tid_cold), orig_epoch_cold + 1);
    assert!(
        query_journal_event_types(&db, &tid_cold)
            .iter()
            .any(|t| t == "agy.session.model_family_reset")
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r8_01_active_turn_and_pending_interaction_reject_mode_and_thinking_only_updates_409() {
    let dir = wo211a_temp_dir("p1-r8-01-active-turn-mode-409");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let (release_tx, release_rx) = flume::bounded::<()>(4);
    let release_rx = Arc::new(release_rx);
    let prompt_started_tx_slot = Arc::new(Mutex::new(None::<flume::Sender<()>>));
    let (prompt_started_tx, prompt_started_rx) = flume::bounded::<()>(2);
    *prompt_started_tx_slot.lock().unwrap() = Some(prompt_started_tx);
    let (perm_replied_tx, perm_replied_rx) = flume::bounded::<serde_json::Value>(2);
    let recorded_rpcs = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let recorded_ref = Arc::clone(&recorded_rpcs);
    let sess_seq = Arc::new(AtomicU64::new(1));

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let release_rx = Arc::clone(&release_rx);
        let prompt_started_slot = Arc::clone(&prompt_started_tx_slot);
        let perm_replied_tx = perm_replied_tx.clone();
        let recorded = Arc::clone(&recorded_ref);
        let seq = Arc::clone(&sess_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r8-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r8-01 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let make_opts = |m: &str, t: &str| {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": m,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": t,
                        "options": [
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                if method.is_empty() && id.as_ref().and_then(|v| v.as_i64()) == Some(9801) {
                    let _ = perm_replied_tx.send(msg);
                    line.clear();
                    continue;
                }
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r8-01-mock", "version": "1.8.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r8-01-sess-{n}");
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" },
                                            { "id": "auto", "name": "Auto" }
                                        ]
                                    },
                                    "configOptions": make_opts("gemini-3-pro", "medium")
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        let text = params["prompt"]
                            .as_array()
                            .and_then(|arr| arr.first())
                            .and_then(|p| p["text"].as_str())
                            .unwrap_or("");
                        if text.contains("HOLD_TURN") {
                            if let Some(tx) = prompt_started_slot.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                            let _ = release_rx.recv_timeout(Duration::from_secs(10));
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": active_sid,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": "r8-01-turn-intact" }
                                        }
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 9801,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": active_sid,
                                        "toolCall": {
                                            "toolCallId": "call-r8-01",
                                            "name": "run_command",
                                            "kind": "execute",
                                            "args": { "CommandLine": "echo r8-01" }
                                        },
                                        "options": [
                                            { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                        ]
                                    }
                                }),
                            );
                        } else {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "stopReason": "end_turn" }
                                }),
                            );
                        }
                    }
                    "session/set_mode" => {
                        let mode = params["modeId"].as_str().unwrap_or("").to_string();
                        recorded.lock().unwrap().push(("session/set_mode".into(), mode.clone()));
                        if mode == "auto" {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32002, "message": "mock rejected auto mode" }
                                }),
                            );
                        } else {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                        }
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        recorded
                            .lock()
                            .unwrap()
                            .push(("session/set_config_option".into(), format!("{cfg}={val}")));
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts("gemini-3-pro", "medium") }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r8-01", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r8-01", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r8-01"), "sws-r8-01");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "HOLD_TURN".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create active agy thread for r8-01");
        created.thread_id
    });
    prompt_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock must receive active HOLD_TURN prompt");
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    recorded_rpcs.lock().unwrap().clear();

    // Part 1: Active foreground turn running -> pure permission_mode (both valid and
    // mock-rejected) AND pure thinking_level updates MUST return 409 immediately without touching
    // or tearing down the live ACP client/turn!
    for req in [
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("plan".into()),
        },
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("auto".into()),
        },
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        },
    ] {
        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&req)
                .await
                .expect_err("pure mode/thinking update during active turn must return 409")
        });
        assert_eq!(err.status_code, 409);
        assert_eq!(err.code, "config_update_failed");
    }
    assert!(
        recorded_rpcs.lock().unwrap().is_empty(),
        "P1-R8-01(turn): zero live ACP RPCs may be dispatched during active turn: {:?}",
        recorded_rpcs.lock().unwrap()
    );
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R8-01(turn): active ACP client MUST remain alive and untouched"
    );
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta_turn = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_turn.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_turn.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_turn.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default")
    );

    // Release the held turn and verify it completes intact + opens the pending permission card.
    release_tx.send(()).unwrap();
    let mut saw_completed = false;
    let mut pending_interaction_id: Option<String> = None;
    let wait_done = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_done && (!saw_completed || pending_interaction_id.is_none()) {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: crate::model::ThreadRunState::Completed,
                    ..
                } if thread_id == tid => {
                    saw_completed = true;
                }
                CoreEvent::InteractionRequested {
                    updated_thread,
                    item,
                } if updated_thread.id == tid => {
                    if let TranscriptItem::Interaction { card, .. } = item.item {
                        pending_interaction_id = Some(card.id);
                    }
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_completed,
        "P1-R8-01(turn): active turn must complete cleanly after 409 rejections"
    );
    let interaction_id =
        pending_interaction_id.expect("pending interaction must arrive after turn completion");
    assert_eq!(server.handle.test_agy_pending_interaction_count(&tid), 1);
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    recorded_rpcs.lock().unwrap().clear();

    // Part 2: Pending user interaction (no active turn) -> pure permission_mode AND pure
    // thinking_level updates MUST also return 409 immediately with live client and pending
    // interaction 100% intact!
    for req in [
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("plan".into()),
        },
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("auto".into()),
        },
        RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        },
    ] {
        let err = rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.update_thread_config(&req)
                .await
                .expect_err("pure mode/thinking update with pending interaction must return 409")
        });
        assert_eq!(err.status_code, 409);
        assert_eq!(err.code, "config_update_failed");
    }
    assert!(
        recorded_rpcs.lock().unwrap().is_empty(),
        "P1-R8-01(interaction): zero live ACP RPCs may be dispatched with pending interaction"
    );
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R8-01(interaction): live ACP client MUST remain alive"
    );
    assert_eq!(
        server.handle.test_agy_pending_interaction_count(&tid),
        1,
        "P1-R8-01(interaction): pending interaction MUST remain intact and uncancelled"
    );
    let meta_pending = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_pending.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_pending.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_pending.permission_mode.as_deref(), Some("default"));

    // Resolve the pending interaction and verify the ACP mock receives the real approval reply.
    server
        .handle
        .try_send(UiCommand::ResolveApproval {
            thread_id: tid.clone(),
            interaction_id,
            approved: true,
            note: None,
        })
        .unwrap();
    let reply = perm_replied_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("P1-R8-01: intact ACP client must still deliver approval reply to server");
    assert_eq!(reply["id"], 9801);
    assert_eq!(server.handle.test_agy_pending_interaction_count(&tid), 0);

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r8_03_split_suppression_preserves_independent_mode_and_config_updates() {
    let dir = wo211a_temp_dir("p1-r8-03-split-suppression");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let sess_seq = Arc::new(AtomicU64::new(1));
    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let seq = Arc::clone(&sess_seq);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r8-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r8-03 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let mut cur_model = "gemini-3-pro".to_string();
            let mut cur_thought = "medium".to_string();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            let make_opts = |m: &str, t: &str| {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": m,
                        "options": [
                            { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                            { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought Level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": t,
                        "options": [
                            { "value": "medium", "name": "Medium" },
                            { "value": "high", "name": "High" }
                        ]
                    }
                ])
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r8-03-mock", "version": "1.8.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        active_sid = format!("agy-r8-03-sess-{n}");
                        cur_model = "gemini-3-pro".to_string();
                        cur_thought = "medium".to_string();
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": cur_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&cur_model, &cur_thought)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        if cfg == "thought_level" {
                            cur_thought = val.to_string();
                        } else if cfg == "model" {
                            cur_model = val.to_string();
                        }
                        let opts = make_opts(&cur_model, &cur_thought);
                        // Case 1: While thinking-only update holds `suppress_config_updates`,
                        // emit BOTH a redundant `config_option_update` (must be suppressed) AND
                        // a genuine independent `current_mode_update("plan")` (MUST pass through!).
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": "plan"
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": opts }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or(&active_sid)
                            .to_string();
                        let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        // Case 2: While mode-only update holds `suppress_mode_updates`,
                        // emit BOTH a redundant `current_mode_update` (must be suppressed) AND
                        // a genuine independent `config_option_update(Flash, medium)` (MUST pass through!).
                        cur_model = "gemini-3-flash".to_string();
                        cur_thought = "medium".to_string();
                        let opts = make_opts(&cur_model, &cur_thought);
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": mode
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts
                                    }
                                }
                            }),
                        );
                        send(&mut w, json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }));
                    }
                    "session/prompt" => {
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(&mut w, json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }));
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r8-03", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r8-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r8-03"), "sws-r8-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed thread for r8-03".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create seeded thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // Case 1: Thinking-only update -> independent `current_mode_update("plan")` MUST NOT be dropped!
    let res_thinking = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("thinking-only update must succeed")
    });
    assert_eq!(res_thinking.thinking_level, Some(ThinkingLevel::High));

    let mut saw_plan_mode = false;
    let mut models_loaded_case1 = 0usize;
    let deadline1 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline1 && !saw_plan_mode {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::SessionModeUpdated { thread_id, mode_id }
                    if thread_id == tid && mode_id == "plan" =>
                {
                    saw_plan_mode = true;
                }
                CoreEvent::ModelsLoaded {
                    harness: HarnessKind::Agy,
                    ..
                } => {
                    models_loaded_case1 += 1;
                }
                _ => {}
            }
        }
    }
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
        if matches!(
            seq.event,
            CoreEvent::ModelsLoaded {
                harness: HarnessKind::Agy,
                ..
            }
        ) {
            models_loaded_case1 += 1;
        }
    }
    assert!(
        saw_plan_mode,
        "P1-R8-03(1): thinking-only update MUST NOT drop independent current_mode_update('plan')"
    );
    assert_eq!(
        models_loaded_case1, 1,
        "P1-R8-03(1): redundant config_option_update during thinking-only update must still be suppressed"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan")
    );
    let meta1 = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta1.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(meta1.permission_mode.as_deref(), Some("plan"));

    // Case 2: Mode-only update -> independent `config_option_update(Flash, medium)` MUST NOT be dropped!
    let res_mode = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("default".into()),
        })
        .await
        .expect("mode-only update must succeed")
    });
    assert_eq!(res_mode.permission_mode.as_deref(), Some("default"));

    let mut saw_external_cfg = false;
    let mut mode_events_case2 = Vec::new();
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline2 && !saw_external_cfg {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
            match seq.event {
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid
                    && model_id.as_deref() == Some("gemini-3-flash")
                    && thinking_level == Some(ThinkingLevel::Medium) =>
                {
                    saw_external_cfg = true;
                }
                CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                    mode_events_case2.push(mode_id);
                }
                _ => {}
            }
        }
    }
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(80)) {
        if let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            mode_events_case2.push(mode_id);
        }
    }
    assert!(
        saw_external_cfg,
        "P1-R8-03(2): mode-only update MUST NOT drop independent config_option_update(Flash, medium)"
    );
    assert_eq!(
        mode_events_case2,
        vec!["default".to_string()],
        "P1-R8-03(2): redundant current_mode_update during mode-only update must still be suppressed"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default")
    );
    let meta2 = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta2.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta2.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta2.permission_mode.as_deref(), Some("default"));
    let opts2 = server
        .handle
        .test_agy_config_options(&tid)
        .expect("agy_config_options present");
    let model_val2 = opts2
        .iter()
        .find(|o| o.id == "model")
        .map(|o| o.current_value.as_str());
    let thought_val2 = opts2
        .iter()
        .find(|o| o.id == "thought_level")
        .map(|o| o.current_value.as_str());
    assert_eq!(model_val2, Some("gemini-3-flash"));
    assert_eq!(thought_val2, Some("medium"));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r8_02_post_commit_late_intermediate_config_vs_genuine_external_revert() {
    let dir = wo211a_temp_dir("p1-r8-02-recycle-vs-revert-and-409-guard");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct R9MockState {
        model: String,
        thought: String,
        mode: String,
        sid: String,
        emit_bidir_on_next_load: bool,
        set_config_calls: Vec<(String, String)>,
        set_mode_calls: Vec<String>,
        closed_sessions: Vec<String>,
        server_request_replies: Vec<(i64, serde_json::Value)>,
    }

    let sess_seq = Arc::new(AtomicU64::new(1));
    let shared_state = Arc::new(Mutex::new(R9MockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        mode: "default".to_string(),
        sid: String::new(),
        emit_bidir_on_next_load: false,
        set_config_calls: Vec::new(),
        set_mode_calls: Vec::new(),
        closed_sessions: Vec::new(),
        server_request_replies: Vec::new(),
    }));
    let delay_next_rpc_a = Arc::new(AtomicBool::new(true));
    let (late_a_sent_tx, late_a_sent_rx) = flume::bounded::<()>(2);
    // Only populated on-demand for Scenario (b) hot-client external push, and explicitly dropped
    // before any shutdown so pipe EOF closes cleanly.
    let hot_writer_slot: Arc<Mutex<Option<Arc<Mutex<std::io::PipeWriter>>>>> =
        Arc::new(Mutex::new(None));
    let capture_hot_writer = Arc::new(AtomicBool::new(false));

    let state_ref = Arc::clone(&shared_state);
    let delay_flag_ref = Arc::clone(&delay_next_rpc_a);
    let hot_writer_ref = Arc::clone(&hot_writer_slot);
    let capture_writer_ref = Arc::clone(&capture_hot_writer);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let seq = Arc::clone(&sess_seq);
        let state = Arc::clone(&state_ref);
        let delay_flag = Arc::clone(&delay_flag_ref);
        let late_a_tx = late_a_sent_tx.clone();
        let hot_writer_slot = Arc::clone(&hot_writer_ref);
        let capture_writer = Arc::clone(&capture_writer_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r8-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r8-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        if capture_writer.load(Ordering::Acquire) {
            *hot_writer_slot.lock().unwrap() = Some(Arc::clone(&shared_writer));
        }
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut held_rpc_a_notif: Option<serde_json::Value> = None;
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                if msg.get("method").is_none()
                    && let Some(reply_id) = msg.get("id").and_then(|v| v.as_i64())
                {
                    state
                        .lock()
                        .unwrap()
                        .server_request_replies
                        .push((reply_id, msg.clone()));
                    line.clear();
                    continue;
                }
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r8-02-r9-mock", "version": "1.9.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let sid = format!("agy-r8-02-sess-{n}");
                        let (m, t, mode) = {
                            let mut st = state.lock().unwrap();
                            st.model = "gemini-3-pro".to_string();
                            st.thought = "medium".to_string();
                            st.mode = "default".to_string();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r8-02-loaded")
                            .to_string();
                        let (m, t, mode, emit_bidir) = {
                            let mut st = state.lock().unwrap();
                            st.sid = req_sid.clone();
                            let bidir = st.emit_bidir_on_next_load;
                            st.emit_bidir_on_next_load = false;
                            (st.model.clone(), st.thought.clone(), st.mode.clone(), bidir)
                        };
                        if emit_bidir {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 901,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": req_sid,
                                        "toolCall": {
                                            "toolCallId": "call-r9-901",
                                            "name": "run_command",
                                            "kind": "execute",
                                            "args": { "CommandLine": "echo r9-bidir" }
                                        },
                                        "options": [
                                            { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                        ]
                                    }
                                }),
                            );
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 902,
                                    "method": "elicitation/create",
                                    "params": {
                                        "sessionId": req_sid,
                                        "mode": "form",
                                        "message": "R9 Cold-Resume Elicitation",
                                        "requestedSchema": {
                                            "type": "object",
                                            "title": "R9Choice",
                                            "properties": {
                                                "answer": { "type": "string", "title": "Answer" }
                                            }
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        {
                            let mut st = state.lock().unwrap();
                            st.mode = mode.clone();
                            st.set_mode_calls.push(mode);
                        }
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid) = {
                            let mut st = state.lock().unwrap();
                            st.set_config_calls.push((cfg.to_string(), val.to_string()));
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            (st.model.clone(), st.thought.clone(), st.sid.clone())
                        };
                        let opts = make_opts(&m, &t);
                        if cfg == "model" && delay_flag.load(Ordering::Acquire) {
                            // Hold RPC A's intermediate notification `(Flash, medium)` so it tries
                            // to arrive 150ms AFTER RPC B commits!
                            held_rpc_a_notif = Some(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts
                                    }
                                }
                            }));
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": opts }
                            }),
                        );
                        if cfg == "thought_level"
                            && delay_flag.swap(false, Ordering::AcqRel)
                            && let Some(late_a_notif) = held_rpc_a_notif.take()
                        {
                            let writer_clone = Arc::clone(&shared_writer);
                            let sent_tx = late_a_tx.clone();
                            thread::spawn(move || {
                                // Sleep 150ms post-commit before attempting to send RPC A's stale
                                // intermediate notification `(Flash, medium)`.
                                thread::sleep(Duration::from_millis(150));
                                let s = serde_json::to_string(&late_a_notif).unwrap();
                                {
                                    let mut w = writer_clone.lock().unwrap();
                                    let _ = w.write_all(s.as_bytes());
                                    let _ = w.write_all(b"\n");
                                    let _ = w.flush();
                                }
                                let _ = sent_tx.send(());
                            });
                        }
                    }
                    "session/close" => {
                        let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                        state.lock().unwrap().closed_sessions.push(sid);
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    "session/prompt" => {
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r8-02", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r8-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r8-02"), "sws-r8-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        let created = rpc
            .create_thread(&RemoteCreateThreadParams {
                shared_workspace_id: sws_id.clone(),
                harness: HarnessKind::Agy,
                model_id: Some("gemini-3-pro".into()),
                thinking_level: Some(ThinkingLevel::Medium),
                first_prompt: "seed thread for r8-02".into(),
                client_op_id: None,
                references: Vec::new(),
                annotations: Vec::new(),
                creation_intent: Some("interactive".into()),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
                permission_mode: Some("default".into()),
            })
            .await
            .expect("create seeded thread");
        created.thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let orig_meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    let orig_sid = orig_meta
        .native_session_id
        .clone()
        .expect("seeded native_session_id");
    let orig_epoch = query_native_epoch(&db, &tid);
    shared_state.lock().unwrap().set_config_calls.clear();

    // Scenario (a): Multi-step `model + thinking` update (`Pro+medium -> Flash+high`).
    // Mock attempts to deliver RPC A's stale intermediate notification `(Flash, medium)` 150ms
    // after commit. Because the idle ACP client is gracefully recycled on multi-step commit, its
    // pipe/channel is closed so the late intermediate notification CANNOT overwrite final state;
    // SQLite & in-memory catalog stay at `(Flash, High)`, `native_session_id` & `native_epoch`
    // stay intact, ZERO `NativeSessionUpdated(None)` / `session/close` / write-probes occur!
    let res_ab = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("multi-step model+thinking update must succeed")
    });
    assert_eq!(res_ab.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(res_ab.thinking_level, Some(ThinkingLevel::High));

    late_a_sent_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("delayed RPC A notification writer must have executed");
    let mut cfg_events_a = Vec::new();
    let mut cleared_native_events_a = Vec::new();
    let drain_until = Instant::now() + Duration::from_millis(350);
    while Instant::now() < drain_until {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60)) {
            match seq.event {
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid => {
                    cfg_events_a.push((model_id, thinking_level));
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id,
                    native_session_id: None,
                } if thread_id == tid => {
                    cleared_native_events_a.push(thread_id);
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        cfg_events_a,
        vec![(Some("gemini-3-flash".to_string()), Some(ThinkingLevel::High))],
        "P1-R8-02(a)/R9: late intermediate RPC A notification MUST NOT regress ThreadConfigUpdated"
    );
    assert!(
        cleared_native_events_a.is_empty(),
        "P1-R8-02(a)/R9: graceful recycle MUST NOT emit NativeSessionUpdated(None)"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R8-02(a)/R9: idle ACP client MUST be gracefully recycled after multi-step commit"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(
            st.set_config_calls,
            vec![
                ("model".to_string(), "gemini-3-flash".to_string()),
                ("thought_level".to_string(), "high".to_string()),
            ],
            "P1-R8-02(a)/R9: ZERO write-probe session/set_config_option RPCs may be sent"
        );
        assert!(
            st.closed_sessions.is_empty(),
            "P1-R8-02(a)/R9: graceful recycle MUST NOT call session/close: {:?}",
            st.closed_sessions
        );
    }
    let meta_a = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_a.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta_a.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(
        meta_a.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R8-02(a)/R9: SQLite native_session_id MUST remain intact"
    );
    assert_eq!(
        query_native_epoch(&db, &tid),
        orig_epoch,
        "P1-R8-02(a)/R9: native_epoch MUST NOT advance on graceful recycle"
    );
    assert!(
        !query_journal_event_types(&db, &tid)
            .iter()
            .any(|t| t == "agy.session.model_family_reset"),
        "P1-R8-02(a)/R9: graceful recycle MUST NOT write model_family_reset journal"
    );
    let opts_a = server
        .handle
        .test_agy_config_options(&tid)
        .expect("agy_config_options must be preserved after graceful recycle");
    assert_eq!(
        opts_a
            .iter()
            .find(|o| o.id == "model")
            .map(|o| o.current_value.as_str()),
        Some("gemini-3-flash")
    );
    assert_eq!(
        opts_a
            .iter()
            .find(|o| o.id == "thought_level")
            .map(|o| o.current_value.as_str()),
        Some("high"),
        "P1-R8-02(a)/R9: in-memory catalog MUST preserve final committed 'high'"
    );

    // Scenario (b): Next single-step update (mode-only `plan`) cleanly cold-resumes the preserved
    // `native_session_id` via `session/load` and keeps the hot client alive; a subsequent
    // single-step update (`thinking_level` only) ALSO keeps the hot client alive; and a genuine
    // external notification reverting back to historical value `(Flash, medium)` on that hot
    // session applies 100% immediately with ZERO write-probes and ZERO swallowing!
    capture_hot_writer.store(true, Ordering::Release);
    shared_state.lock().unwrap().set_config_calls.clear();
    let res_mode = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("single-step mode update cold-resume must succeed")
    });
    capture_hot_writer.store(false, Ordering::Release);
    assert_eq!(res_mode.permission_mode.as_deref(), Some("plan"));
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R8-02(b)/R9: single-step mode update MUST keep the hot ACP client alive"
    );
    assert_eq!(
        server.handle.test_agy_session_id(&tid).as_deref(),
        Some(orig_sid.as_str()),
        "P1-R8-02(b)/R9: cold-resume MUST reload the preserved native_session_id"
    );
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    // Push genuine external revert back to historical `(Flash, medium)` directly on the hot session!
    {
        let sid = {
            let mut st = shared_state.lock().unwrap();
            st.model = "gemini-3-flash".to_string();
            st.thought = "medium".to_string();
            st.sid.clone()
        };
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-flash", "medium")
                }
            }
        });
        let w_arc = hot_writer_slot
            .lock()
            .unwrap()
            .clone()
            .expect("live hot mock writer");
        let s = serde_json::to_string(&notif).unwrap();
        let mut w = w_arc.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadConfigUpdated {
            thread_id,
            model_id,
            thinking_level,
        } if thread_id == tid
            && model_id.as_deref() == Some("gemini-3-flash")
            && thinking_level == Some(ThinkingLevel::Medium) =>
        {
            Some(())
        }
        _ => None,
    });
    let meta_b = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_b.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(
        meta_b.thinking_level,
        Some(ThinkingLevel::Medium),
        "P1-R8-02(b)/R9: genuine external revert to historical (Flash, medium) MUST apply immediately"
    );
    let opts_b = server
        .handle
        .test_agy_config_options(&tid)
        .expect("agy_config_options present after scenario b");
    assert_eq!(
        opts_b
            .iter()
            .find(|o| o.id == "thought_level")
            .map(|o| o.current_value.as_str()),
        Some("medium")
    );
    assert!(
        shared_state.lock().unwrap().set_config_calls.is_empty(),
        "P1-R8-02(b)/R9: external revert MUST apply with ZERO write-probe RPCs: {:?}",
        shared_state.lock().unwrap().set_config_calls
    );

    // Also verify a single-step `thinking_level` update keeps the hot client alive and allows an
    // immediate external revert right after.
    let res_single = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("single-step thinking update must succeed")
    });
    assert_eq!(res_single.thinking_level, Some(ThinkingLevel::High));
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R8-02(b)/R9: single-step thinking update MUST keep the hot ACP client alive"
    );

    // Drop external pipe writer reference before shutting down the hot client for Scenario (c).
    *hot_writer_slot.lock().unwrap() = None;
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    // Scenario (c): Cold-resume `session/load` emits pending bidirectional interactions
    // (`PermissionRequested(901)` + `ElicitationRequested(902)`) while the caller simultaneously
    // requests a multi-step `model + thinking` (+ `permission_mode`) update -> MUST reject with
    // 409 BEFORE dispatching any `session/set_mode` / `session/set_config_option` RPC, cancel
    // both bidirectional requests, tear down the temporary client, write ZERO DB / journal
    // entries, and leave ZERO orphaned pending interactions!
    {
        let mut st = shared_state.lock().unwrap();
        st.emit_bidir_on_next_load = true;
        st.set_config_calls.clear();
        st.set_mode_calls.clear();
        st.server_request_replies.clear();
    }
    let journal_before_c = query_journal_event_types(&db, &tid);
    let err_c = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            permission_mode: Some("default".into()),
        })
        .await
        .expect_err("cold-resume with pending bidir interactions + multi-step update MUST fail 409")
    });
    assert_eq!(
        err_c.status_code, 409,
        "P1-R9(c): expected 409 Conflict, got {err_c:?}"
    );
    assert_eq!(err_c.code, "config_update_failed");
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R9(c): temporary cold-resumed client MUST be torn down on 409 reject"
    );
    assert_eq!(
        server.handle.test_agy_pending_interaction_count(&tid),
        0,
        "P1-R9(c): ZERO orphaned pending interactions allowed"
    );
    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cancel_deadline {
        let replies = shared_state.lock().unwrap().server_request_replies.clone();
        if replies.iter().any(|(id, _)| *id == 901) && replies.iter().any(|(id, _)| *id == 902) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    {
        let st = shared_state.lock().unwrap();
        assert!(
            st.server_request_replies.iter().any(|(id, _)| *id == 901),
            "P1-R9(c): pending PermissionRequested(901) MUST be cancelled: {:?}",
            st.server_request_replies
        );
        assert!(
            st.server_request_replies.iter().any(|(id, _)| *id == 902),
            "P1-R9(c): pending ElicitationRequested(902) MUST be cancelled: {:?}",
            st.server_request_replies
        );
        assert!(
            st.set_mode_calls.is_empty(),
            "P1-R9(c): MUST reject BEFORE dispatching session/set_mode: {:?}",
            st.set_mode_calls
        );
        assert!(
            st.set_config_calls.is_empty(),
            "P1-R9(c): MUST reject BEFORE dispatching session/set_config_option: {:?}",
            st.set_config_calls
        );
        assert!(
            st.closed_sessions.is_empty(),
            "P1-R9(c): teardown MUST NOT call session/close: {:?}",
            st.closed_sessions
        );
    }
    let meta_c = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_c.model_id.as_deref(),
        Some("gemini-3-flash"),
        "P1-R9(c): SQLite model_id MUST remain untouched"
    );
    assert_eq!(
        meta_c.thinking_level,
        Some(ThinkingLevel::High),
        "P1-R9(c): SQLite thinking_level MUST remain untouched"
    );
    assert_eq!(
        meta_c.permission_mode.as_deref(),
        Some("plan"),
        "P1-R9(c): SQLite permission_mode MUST remain untouched"
    );
    assert_eq!(
        meta_c.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R9(c): SQLite native_session_id MUST remain untouched"
    );
    assert_eq!(
        query_journal_event_types(&db, &tid),
        journal_before_c,
        "P1-R9(c): event_journal MUST remain untouched on 409 reject"
    );
    let mut leaked_c = Vec::new();
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        if matches!(
            seq.event,
            CoreEvent::InteractionRequested { .. }
                | CoreEvent::ThreadConfigUpdated { .. }
                | CoreEvent::SessionModeUpdated { .. }
                | CoreEvent::ModelsLoaded { .. }
                | CoreEvent::ThinkingLevelsLoaded { .. }
                | CoreEvent::AgyModesLoaded { .. }
                | CoreEvent::NativeSessionUpdated { .. }
        ) {
            leaked_c.push(format!("{:?}", seq.event));
        }
    }
    assert!(
        leaked_c.is_empty(),
        "P1-R9(c): ZERO interaction/config/mode/catalog/session events may leak on 409 reject: {leaked_c:?}"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r10_01_cold_resume_skip_permissions_409_defers_default_mode_reset() {
    let dir = wo211a_temp_dir("p1-r10-01-skip-cold-resume-409");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct R10SkipMockState {
        model: String,
        thought: String,
        mode: String,
        emit_bidir_on_next_load: bool,
        set_mode_calls: Vec<String>,
        set_config_calls: Vec<(String, String)>,
        server_request_replies: Vec<(i64, serde_json::Value)>,
    }

    let sess_seq = Arc::new(AtomicU64::new(1));
    let shared_state = Arc::new(Mutex::new(R10SkipMockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        mode: "plan".to_string(),
        emit_bidir_on_next_load: false,
        set_mode_calls: Vec::new(),
        set_config_calls: Vec::new(),
        server_request_replies: Vec::new(),
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let seq = Arc::clone(&sess_seq);
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r10-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r10-01 s2c pipe");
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
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                if msg.get("method").is_none()
                    && let Some(reply_id) = msg.get("id").and_then(|v| v.as_i64())
                {
                    state
                        .lock()
                        .unwrap()
                        .server_request_replies
                        .push((reply_id, msg.clone()));
                    line.clear();
                    continue;
                }
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r10-01-mock", "version": "1.10.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let sid = format!("agy-r10-01-sess-{n}");
                        let (m, t, mode) = {
                            let st = state.lock().unwrap();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r10-01-loaded")
                            .to_string();
                        let (m, t, mode, emit_bidir) = {
                            let mut st = state.lock().unwrap();
                            let bidir = st.emit_bidir_on_next_load;
                            st.emit_bidir_on_next_load = false;
                            (st.model.clone(), st.thought.clone(), st.mode.clone(), bidir)
                        };
                        if emit_bidir {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 951,
                                    "method": "session/request_permission",
                                    "params": {
                                        "sessionId": req_sid,
                                        "toolCall": {
                                            "toolCallId": "call-r10-951",
                                            "name": "run_command",
                                            "kind": "execute",
                                            "args": { "CommandLine": "echo r10-skip-bidir" }
                                        },
                                        "options": [
                                            { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }
                                        ]
                                    }
                                }),
                            );
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 952,
                                    "method": "elicitation/create",
                                    "params": {
                                        "sessionId": req_sid,
                                        "mode": "form",
                                        "message": "R10 Skip Cold-Resume Elicitation",
                                        "requestedSchema": {
                                            "type": "object",
                                            "title": "R10SkipChoice",
                                            "properties": {
                                                "answer": { "type": "string", "title": "Answer" }
                                            }
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        {
                            let mut st = state.lock().unwrap();
                            st.mode = mode.clone();
                            st.set_mode_calls.push(mode);
                        }
                        send(
                            &mut w,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.set_config_calls.push((cfg.to_string(), val.to_string()));
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&m, &t) }
                            }),
                        );
                    }
                    "session/prompt" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r10-01", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r10-01", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r10-01"), "sws-r10-01");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed plan session for r10-01".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("create seeded plan thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let journal_before = query_journal_event_types(&db, &tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.mode = "plan".to_string();
        st.emit_bidir_on_next_load = true;
        st.set_mode_calls.clear();
        st.set_config_calls.clear();
        st.server_request_replies.clear();
    }

    // Part A: Cold-resume into `dangerously-skip-permissions` from `plan` with pending
    // bidirectional interactions + multi-step `model + thinking` MUST reject with 409 BEFORE
    // sending ANY `session/set_mode` (including `default`) or `session/set_config_option`.
    let err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into()),
        })
        .await
        .expect_err("skip cold-resume with pending bidir + multi-step MUST fail 409")
    });
    assert_eq!(err.status_code, 409, "P1-R10-01: expected 409, got {err:?}");
    assert_eq!(err.code, "config_update_failed");
    assert!(!server.handle.test_has_live_agy_client(&tid));
    assert_eq!(server.handle.test_agy_pending_interaction_count(&tid), 0);

    let cancel_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cancel_deadline {
        let replies = shared_state.lock().unwrap().server_request_replies.clone();
        if replies.iter().any(|(id, _)| *id == 951) && replies.iter().any(|(id, _)| *id == 952) {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    {
        let st = shared_state.lock().unwrap();
        assert!(
            st.set_mode_calls.is_empty(),
            "P1-R10-01: session/set_mode MUST have 0 calls before 409 rejection (no premature default reset): {:?}",
            st.set_mode_calls
        );
        assert!(
            st.set_config_calls.is_empty(),
            "P1-R10-01: session/set_config_option MUST have 0 calls before 409 rejection: {:?}",
            st.set_config_calls
        );
        assert!(st.server_request_replies.iter().any(|(id, _)| *id == 951));
        assert!(st.server_request_replies.iter().any(|(id, _)| *id == 952));
    }
    let meta_after_reject = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_after_reject.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_reject.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_after_reject.permission_mode.as_deref(), Some("plan"));
    assert_eq!(query_journal_event_types(&db, &tid), journal_before);

    // Part B: When NO bidirectional interactions block it, cold-resuming from `plan` into
    // `dangerously-skip-permissions` succeeds and executes the deferred `session/set_mode("default")`.
    let ok = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: None,
            permission_mode: Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into()),
        })
        .await
        .expect("skip cold-resume without blocking bidir must succeed")
    });
    assert_eq!(
        ok.permission_mode.as_deref(),
        Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS)
    );
    assert_eq!(
        shared_state.lock().unwrap().set_mode_calls,
        vec!["default".to_string()],
        "P1-R10-01: deferred session/set_mode('default') must run after 409 guard passes"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r10_02_non_agy_compat_mode_plus_single_model_recycles_idle_client() {
    let dir = wo211a_temp_dir("p1-r10-02-opencode-compat-recycle");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct OpenCodeMockState {
        mode: String,
        model: String,
        sid: String,
        set_mode_calls: Vec<String>,
        set_config_calls: Vec<(String, String)>,
        closed_sessions: Vec<String>,
    }

    let sess_seq = Arc::new(AtomicU64::new(1));
    let shared_state = Arc::new(Mutex::new(OpenCodeMockState {
        mode: "build".to_string(),
        model: "opencode/model-a".to_string(),
        sid: String::new(),
        set_mode_calls: Vec::new(),
        set_config_calls: Vec::new(),
        closed_sessions: Vec::new(),
    }));
    let delay_step1_mode_notif = Arc::new(AtomicBool::new(false));
    let (late_step1_tx, late_step1_rx) = flume::bounded::<()>(2);

    let state_ref = Arc::clone(&shared_state);
    let delay_flag_ref = Arc::clone(&delay_step1_mode_notif);

    let make_opts = |mode: &str, model: &str| {
        json!([
            {
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": mode,
                "options": [
                    { "value": "build", "name": "Build" },
                    { "value": "plan", "name": "Plan" }
                ]
            },
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": model,
                "options": [
                    { "value": "opencode/model-a", "name": "Model A" },
                    { "value": "opencode/model-b", "name": "Model B" }
                ]
            }
        ])
    };

    let opencode_factory: AgyClientFactory = Arc::new(move |_req: &AgySessionLaunchRequest| {
        let seq = Arc::clone(&sess_seq);
        let state = Arc::clone(&state_ref);
        let delay_flag = Arc::clone(&delay_flag_ref);
        let sent_tx = late_step1_tx.clone();
        let (c2s_read, c2s_write) = std::io::pipe().expect("r10-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r10-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut held_step1_notif: Option<serde_json::Value> = None;
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "OpenCode", "version": "1.0.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let sid = format!("opencode-r10-02-sess-{n}");
                        let (mode, model) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.mode.clone(), st.model.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": model,
                                        "availableModels": [
                                            { "modelId": "opencode/model-a", "name": "Model A" },
                                            { "modelId": "opencode/model-b", "name": "Model B" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "build", "name": "Build" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&mode, &model)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let mode = params["modeId"].as_str().unwrap_or("").to_string();
                        state.lock().unwrap().set_mode_calls.push(mode);
                        // Non-Agy OpenCode adapter rejects `session/set_mode` with -32601 so
                        // `AgyClient::session_set_mode` falls back to `session/set_config_option("mode", ...)`.
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "error": {
                                    "code": -32601,
                                    "message": "Method not found: session/set_mode"
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (mode, model, sid) = {
                            let mut st = state.lock().unwrap();
                            st.set_config_calls.push((cfg.to_string(), val.to_string()));
                            if cfg == "mode" {
                                st.mode = val.to_string();
                            } else if cfg == "model" {
                                st.model = val.to_string();
                            }
                            (st.mode.clone(), st.model.clone(), st.sid.clone())
                        };
                        let opts = make_opts(&mode, &model);
                        if cfg == "mode" && delay_flag.load(Ordering::Acquire) {
                            // Hold step-1's intermediate `config_option_update` carrying the
                            // OLD model `opencode/model-a` to try arriving post-commit!
                            held_step1_notif = Some(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts
                                    }
                                }
                            }));
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": opts }
                            }),
                        );
                        if cfg == "model"
                            && delay_flag.swap(false, Ordering::AcqRel)
                            && let Some(stale_notif) = held_step1_notif.take()
                        {
                            let w_clone = Arc::clone(&shared_writer);
                            let done_tx = sent_tx.clone();
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(150));
                                let s = serde_json::to_string(&stale_notif).unwrap();
                                {
                                    let mut w = w_clone.lock().unwrap();
                                    let _ = w.write_all(s.as_bytes());
                                    let _ = w.write_all(b"\n");
                                    let _ = w.flush();
                                }
                                let _ = done_tx.send(());
                            });
                        }
                    }
                    "session/close" => {
                        let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                        state.lock().unwrap().closed_sessions.push(sid);
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    "session/prompt" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_for_harness(
            HarnessKind::OpenCode,
            s2c_read,
            c2s_write,
        ))
    });

    let srv_dir = dir.join("srv-r10-02");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r10-02.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let mut extra_acp = BTreeMap::new();
    extra_acp.insert(HarnessKind::OpenCode, opencode_factory);
    let srv_handle = CoreRuntime::spawn_file_with_all_and_acp_factories(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        None,
        extra_acp,
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    srv_handle.peer_shared.set_live_catalog_models(
        HarnessKind::OpenCode,
        vec![
            "opencode/model-a".to_string(),
            "opencode/model-b".to_string(),
        ],
    );
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r10-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r10-02"), "sws-r10-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::OpenCode,
            model_id: Some("opencode/model-a".into()),
            thinking_level: None,
            first_prompt: "seed opencode hot session".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("build".into()),
        })
        .await
        .expect("create seeded OpenCode thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let orig_sid = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap()
        .native_session_id
        .expect("OpenCode native_session_id");
    {
        let mut st = shared_state.lock().unwrap();
        st.set_mode_calls.clear();
        st.set_config_calls.clear();
        st.closed_sessions.clear();
    }
    delay_step1_mode_notif.store(true, Ordering::Release);

    // Combined `permission_mode: plan` (falls back to `session/set_config_option("mode", "plan")`)
    // + single `model_id: opencode/model-b` (`thinking_level: None`) => 1 + 1 = 2 config RPCs =>
    // MUST trigger post-commit graceful recycle so delayed step-1 notification carrying
    // `opencode/model-a` can never clobber `opencode/model-b`.
    let resp = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("opencode/model-b".into()),
            thinking_level: None,
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("OpenCode compat mode + single model update must succeed")
    });
    assert_eq!(resp.model_id.as_deref(), Some("opencode/model-b"));
    assert_eq!(resp.permission_mode.as_deref(), Some("plan"));

    late_step1_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("delayed step-1 compat notification writer must finish");
    let drain_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < drain_until {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(60));
    }

    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R10-02: non-Agy mode fallback (1) + single model RPC (1) = 2 MUST trigger graceful idle recycle"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.set_mode_calls, vec!["plan".to_string()]);
        assert_eq!(
            st.set_config_calls,
            vec![
                ("mode".to_string(), "plan".to_string()),
                ("model".to_string(), "opencode/model-b".to_string()),
            ]
        );
        assert!(
            st.closed_sessions.is_empty(),
            "P1-R10-02: graceful recycle must not call session/close"
        );
    }
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta.model_id.as_deref(),
        Some("opencode/model-b"),
        "P1-R10-02: delayed step-1 compat notification MUST NOT clobber model_id back to model-a"
    );
    assert_eq!(meta.permission_mode.as_deref(), Some("plan"));
    assert_eq!(meta.native_session_id.as_deref(), Some(orig_sid.as_str()));
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan")
    );
    let opts = server
        .handle
        .test_agy_config_options(&tid)
        .expect("preserved agy_config_options");
    assert_eq!(
        opts.iter()
            .find(|o| o.id == "model")
            .map(|o| o.current_value.as_str()),
        Some("opencode/model-b")
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r10_03_active_background_tasks_and_subagents_block_remote_update_409() {
    let dir = wo211a_temp_dir("p1-r10-03-bg-guard-409");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct R10BgMockState {
        set_mode_calls: Vec<String>,
        set_config_calls: Vec<(String, String)>,
        closed_sessions: Vec<String>,
    }

    let shared_state = Arc::new(Mutex::new(R10BgMockState::default()));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r10-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r10-03 s2c pipe");
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut w = s2c_write;
            let mut line = String::new();
            let mut active_sid = String::new();
            let send = |w: &mut std::io::PipeWriter, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r10-03-mock", "version": "1.10.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        active_sid = "agy-r10-03-sess-1".to_string();
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": active_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts("gemini-3-pro", "medium")
                                }
                            }),
                        );
                    }
                    "session/prompt" => {
                        // Spawn both a detached background task and a running subagent before
                        // completing the foreground prompt turn.
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": active_sid,
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-r10-bg-task",
                                        "name": "run_command",
                                        "kind": "execute",
                                        "status": "completed",
                                        "rawInput": { "CommandLine": "cargo test --long" },
                                        "rawOutput": format!(
                                            "Tool is running as a background task with task id: {active_sid}/task-1"
                                        )
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": active_sid,
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": "tc-r10-bg-sub",
                                        "name": "invoke_subagent",
                                        "status": "completed",
                                        "rawOutput": { "conversationId": "sub-r10-03-worker" }
                                    }
                                }
                            }),
                        );
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        state
                            .lock()
                            .unwrap()
                            .set_mode_calls
                            .push(params["modeId"].as_str().unwrap_or("").to_string());
                        send(
                            &mut w,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/set_config_option" => {
                        state.lock().unwrap().set_config_calls.push((
                            params["configId"].as_str().unwrap_or("").to_string(),
                            params["value"].as_str().unwrap_or("").to_string(),
                        ));
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts("gemini-3-pro", "medium") }
                            }),
                        );
                    }
                    "session/close" => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(params["sessionId"].as_str().unwrap_or("").to_string());
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r10-03", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r10-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r10-03"), "sws-r10-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "spawn detached task and subagent".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create agy thread with background work")
        .thread_id
    });

    // Wait until foreground PromptCompleted has finished and thread entered background listening
    // state with detached_task_count == 1 && running_subagent_count == 1.
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Running { action_summary },
            ..
        } if thread_id == tid && action_summary.starts_with("后台监听中") => Some(()),
        _ => None,
    });
    let (tasks_before, subs_before, _) = server.handle.test_agy_background_counts(&tid);
    assert_eq!(tasks_before, 1, "detached task must be tracked");
    assert_eq!(subs_before, 1, "running subagent must be tracked");
    let orig_sid = server
        .handle
        .test_agy_session_id(&tid)
        .expect("live session id");
    {
        let mut st = shared_state.lock().unwrap();
        st.set_mode_calls.clear();
        st.set_config_calls.clear();
        st.closed_sessions.clear();
    }

    // Remote multi-step config update MUST return 409 immediately without sending any ACP RPC,
    // without recycling/closing the live client, and without disturbing the background tracker!
    let err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("active background task/subagent MUST reject remote update with 409")
    });
    assert_eq!(err.status_code, 409, "P1-R10-03: expected 409, got {err:?}");
    assert_eq!(err.code, "config_update_failed");

    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R10-03: live ACP client MUST remain intact when background tasks/subagents run"
    );
    assert_eq!(
        server.handle.test_agy_session_id(&tid).as_deref(),
        Some(orig_sid.as_str())
    );
    let (tasks_after, subs_after, _) = server.handle.test_agy_background_counts(&tid);
    assert_eq!(
        (tasks_after, subs_after),
        (1, 1),
        "P1-R10-03: background tracker MUST remain completely intact after 409 reject"
    );
    {
        let st = shared_state.lock().unwrap();
        assert!(st.set_mode_calls.is_empty());
        assert!(st.set_config_calls.is_empty());
        assert!(st.closed_sessions.is_empty());
    }
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta.permission_mode.as_deref(), Some("default"));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r10_04_multi_step_recycle_drains_independent_mode_update() {
    let dir = wo211a_temp_dir("p1-r10-04-drain-mode-before-recycle");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct R10DrainMockState {
        model: String,
        thought: String,
        sid: String,
    }

    let shared_state = Arc::new(Mutex::new(R10DrainMockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        sid: String::new(),
    }));
    let emit_independent_mode_on_step2 = Arc::new(AtomicBool::new(false));
    let (late_step1_tx, late_step1_rx) = flume::bounded::<()>(2);

    let state_ref = Arc::clone(&shared_state);
    let mode_flag_ref = Arc::clone(&emit_independent_mode_on_step2);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let mode_flag = Arc::clone(&mode_flag_ref);
        let sent_tx = late_step1_tx.clone();
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r10-04 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r10-04 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut held_step1_notif: Option<serde_json::Value> = None;
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r10-04-mock", "version": "1.10.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let sid = "agy-r10-04-sess-1".to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            (st.model.clone(), st.thought.clone(), st.sid.clone())
                        };
                        let opts = make_opts(&m, &t);
                        if cfg == "model" && mode_flag.load(Ordering::Acquire) {
                            held_step1_notif = Some(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts
                                    }
                                }
                            }));
                        }
                        if cfg == "thought_level" && mode_flag.swap(false, Ordering::AcqRel) {
                            // Emit an independent external `current_mode_update(plan)` on the
                            // wire BEFORE sending step 2's response so it is queued in
                            // `client.event_rx` when post-commit recycle drains independent events.
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "current_mode_update",
                                            "currentModeId": "plan"
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": opts }
                            }),
                        );
                        if cfg == "thought_level"
                            && let Some(stale_notif) = held_step1_notif.take()
                        {
                            let w_clone = Arc::clone(&shared_writer);
                            let done_tx = sent_tx.clone();
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(150));
                                let s = serde_json::to_string(&stale_notif).unwrap();
                                {
                                    let mut w = w_clone.lock().unwrap();
                                    let _ = w.write_all(s.as_bytes());
                                    let _ = w.write_all(b"\n");
                                    let _ = w.flush();
                                }
                                let _ = done_tx.send(());
                            });
                        }
                    }
                    "session/prompt" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r10-04", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r10-04", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r10-04"), "sws-r10-04");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed hot session for r10-04".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create seeded thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    emit_independent_mode_on_step2.store(true, Ordering::Release);
    let resp = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("pure model+thinking multi-step update must succeed")
    });
    assert_eq!(resp.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(resp.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(
        resp.permission_mode.as_deref(),
        Some("plan"),
        "P1-R10-04: response permission_mode should reflect drained external current_mode_update(plan)"
    );

    late_step1_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("delayed step-1 writer must finish");
    let mut saw_mode_plan_event = false;
    let drain_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < drain_until {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60))
            && let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
            && mode_id == "plan"
        {
            saw_mode_plan_event = true;
        }
    }

    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R10-04: idle ACP client must still be gracefully recycled after draining independent events"
    );
    assert!(
        saw_mode_plan_event,
        "P1-R10-04: drained independent current_mode_update(plan) MUST emit SessionModeUpdated('plan')"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan"),
        "P1-R10-04: agy_current_modes MUST retain 'plan' after client recycle"
    );
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta.permission_mode.as_deref(),
        Some("plan"),
        "P1-R10-04: SQLite permission_mode MUST be updated to 'plan' and never lost"
    );
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(
        meta.thinking_level,
        Some(ThinkingLevel::High),
        "P1-R10-04: delayed step-1 notification MUST NOT regress thinking_level"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r10_05_local_multi_step_config_update_recycles_idle_client_and_blocks_late_step1() {
    let dir = wo211a_temp_dir("p1-r10-05-local-multi-step-recycle");
    let db_path = dir.join("local-r10-05.sqlite");
    let ws_dir = dir.join("ws-local-r10-05");
    std::fs::create_dir_all(&ws_dir).unwrap();

    #[derive(Default)]
    struct LocalR10MockState {
        model: String,
        thought: String,
        sid: String,
        next_session_seq: usize,
        bg_task_seq: usize,
        spawn_bg_on_next_prompt: bool,
        set_config_calls: Vec<(String, String)>,
        prompt_configs: Vec<(String, String)>,
        session_load_count: usize,
        closed_sessions: Vec<String>,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let shared_state = Arc::new(Mutex::new(LocalR10MockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        sid: String::new(),
        next_session_seq: 0,
        bg_task_seq: 0,
        spawn_bg_on_next_prompt: false,
        set_config_calls: Vec::new(),
        prompt_configs: Vec::new(),
        session_load_count: 0,
        closed_sessions: Vec::new(),
        active_writer: None,
    }));
    let delay_step1_and_emit_mode = Arc::new(AtomicBool::new(false));
    let (late_step1_tx, late_step1_rx) = flume::bounded::<()>(4);

    let state_ref = Arc::clone(&shared_state);
    let delay_flag_ref = Arc::clone(&delay_step1_and_emit_mode);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" },
                    { "value": "claude-sonnet-4", "name": "Claude Sonnet 4" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let delay_flag = Arc::clone(&delay_flag_ref);
        let sent_tx = late_step1_tx.clone();
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r10-05 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r10-05 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut held_step1_notif: Option<serde_json::Value> = None;
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r10-05-local-mock", "version": "1.10.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let (sid, m, t) = {
                            let mut st = state.lock().unwrap();
                            st.next_session_seq += 1;
                            let sid = format!("agy-r10-05-local-sess-{}", st.next_session_seq);
                            st.sid = sid.clone();
                            (sid, st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "claude-sonnet-4", "name": "Claude Sonnet 4" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r10-05-local-sess-1")
                            .to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.session_load_count += 1;
                            st.sid = req_sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" },
                                            { "modelId": "claude-sonnet-4", "name": "Claude Sonnet 4" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "plan",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid) = {
                            let mut st = state.lock().unwrap();
                            st.set_config_calls.push((cfg.to_string(), val.to_string()));
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            (st.model.clone(), st.thought.clone(), st.sid.clone())
                        };
                        let opts = make_opts(&m, &t);
                        if cfg == "model" && delay_flag.load(Ordering::Acquire) {
                            held_step1_notif = Some(json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": opts
                                    }
                                }
                            }));
                        }
                        if cfg == "thought_level" && delay_flag.swap(false, Ordering::AcqRel) {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "current_mode_update",
                                            "currentModeId": "plan"
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": opts }
                            }),
                        );
                        if cfg == "thought_level"
                            && let Some(stale_notif) = held_step1_notif.take()
                        {
                            let w_clone = Arc::clone(&shared_writer);
                            let done_tx = sent_tx.clone();
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(150));
                                let s = serde_json::to_string(&stale_notif).unwrap();
                                {
                                    let mut w = w_clone.lock().unwrap();
                                    let _ = w.write_all(s.as_bytes());
                                    let _ = w.write_all(b"\n");
                                    let _ = w.flush();
                                }
                                let _ = done_tx.send(());
                            });
                        }
                    }
                    "session/close" => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(params["sessionId"].as_str().unwrap_or("").to_string());
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    "session/prompt" => {
                        let (spawn_bg, sid, task_seq) = {
                            let mut st = state.lock().unwrap();
                            let m = st.model.clone();
                            let t = st.thought.clone();
                            st.prompt_configs.push((m, t));
                            let bg = st.spawn_bg_on_next_prompt;
                            st.spawn_bg_on_next_prompt = false;
                            let seq = if bg {
                                st.bg_task_seq += 1;
                                st.bg_task_seq
                            } else {
                                0
                            };
                            (bg, st.sid.clone(), seq)
                        };
                        if spawn_bg {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": format!("tc-local-bg-{task_seq}"),
                                            "name": "run_command",
                                            "kind": "execute",
                                            "status": "completed",
                                            "rawInput": { "CommandLine": "sleep 60" },
                                            "rawOutput": format!(
                                                "Tool is running as a background task with task id: {sid}/task-{task_seq}"
                                            )
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    struct LocalR10IdleNativeReader;
    impl crate::harness::agy_background::AgyNativeStateReader for LocalR10IdleNativeReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_agy_wake_poll_interval(Duration::from_millis(50))
        .with_agy_wake_expect_timeout(Duration::from_millis(120));
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(LocalR10IdleNativeReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed local hot agy session".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    assert!(handle.test_has_live_agy_client(&tid));

    let db = WorkbenchDb::open(&db_path).expect("open local db");
    let orig_sid = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap()
        .native_session_id
        .expect("local native_session_id");

    // Part A: Local multi-step `UpdateThreadConfig` (`Pro+Medium -> Flash+High`).
    // Delayed step-1 notification `(Flash, Medium)` tries to arrive 150ms post-commit, while an
    // independent `current_mode_update(plan)` arrives right before step-2 returns.
    delay_step1_and_emit_mode.store(true, Ordering::Release);
    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadConfigUpdated {
            thread_id,
            model_id,
            thinking_level,
        } if thread_id == tid
            && model_id.as_deref() == Some("gemini-3-flash")
            && thinking_level == Some(ThinkingLevel::High) =>
        {
            Some(())
        }
        _ => None,
    });
    late_step1_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("delayed local step-1 notification writer must execute");
    let mut regressed_cfg_events = Vec::new();
    let mut cleared_native_events = Vec::new();
    let drain_until = Instant::now() + Duration::from_millis(350);
    while Instant::now() < drain_until {
        if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(60)) {
            match seq.event {
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid
                    && (model_id.as_deref() != Some("gemini-3-flash")
                        || thinking_level != Some(ThinkingLevel::High)) =>
                {
                    regressed_cfg_events.push((model_id, thinking_level));
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id,
                    native_session_id: None,
                } if thread_id == tid => {
                    cleared_native_events.push(thread_id);
                }
                _ => {}
            }
        }
    }
    assert!(
        regressed_cfg_events.is_empty(),
        "P1-R10-05: delayed step-1 notification MUST NOT regress local ThreadConfigUpdated: {regressed_cfg_events:?}"
    );
    assert!(
        cleared_native_events.is_empty(),
        "P1-R10-05: local graceful recycle MUST NOT clear native_session_id"
    );
    assert!(
        !handle.test_has_live_agy_client(&tid),
        "P1-R10-05: local multi-step config update MUST gracefully recycle the idle ACP client"
    );
    assert!(shared_state.lock().unwrap().closed_sessions.is_empty());

    let meta_a = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_a.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(
        meta_a.thinking_level,
        Some(ThinkingLevel::High),
        "P1-R10-05: SQLite thinking_level MUST stay High and never regress to Medium"
    );
    assert_eq!(
        meta_a.permission_mode.as_deref(),
        Some("plan"),
        "P1-R10-05: drained independent current_mode_update(plan) MUST persist in SQLite"
    );
    assert_eq!(meta_a.native_session_id.as_deref(), Some(orig_sid.as_str()));
    assert_eq!(handle.test_agy_current_mode(&tid).as_deref(), Some("plan"));
    let opts_a = handle
        .test_agy_config_options(&tid)
        .expect("preserved local agy_config_options");
    assert_eq!(
        opts_a
            .iter()
            .find(|o| o.id == "thought_level")
            .map(|o| o.current_value.as_str()),
        Some("high")
    );

    // Part B (P1-R10-05 + P1-R11-04): Local multi-step update while a background task is active
    // MUST skip live ACP config RPCs BEFORE sending them (persist to SQLite only), keep the
    // live client & background task intact, emit zero unisolatable late step-1 notifications,
    // and strictly preserve SQLite `Pro + Medium` even with delayed notifications armed.
    shared_state.lock().unwrap().spawn_bg_on_next_prompt = true;
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "cold resume and start bg task".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Running { action_summary },
            ..
        } if thread_id == tid && action_summary.starts_with("后台监听中") => Some(()),
        _ => None,
    });
    assert!(handle.test_has_live_agy_client(&tid));
    assert_eq!(handle.test_agy_background_counts(&tid).0, 1);
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    shared_state.lock().unwrap().set_config_calls.clear();
    // Arm delayed step-1 notifications again: if live multi-step RPCs were erroneously sent
    // while background work is active, a late step-1 notification would arrive and regress
    // SQLite back to `(Pro, High)` because the client cannot be recycled.
    delay_step1_and_emit_mode.store(true, Ordering::Release);

    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadConfigUpdated {
            thread_id,
            model_id,
            thinking_level,
        } if thread_id == tid
            && model_id.as_deref() == Some("gemini-3-pro")
            && thinking_level == Some(ThinkingLevel::Medium) =>
        {
            Some(())
        }
        _ => None,
    });
    let mut part_b_regressed_events = Vec::new();
    let part_b_wait = Instant::now() + Duration::from_millis(300);
    while Instant::now() < part_b_wait {
        if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(60))
            && let CoreEvent::ThreadConfigUpdated {
                thread_id,
                model_id,
                thinking_level,
            } = seq.event
            && thread_id == tid
            && (model_id.as_deref() != Some("gemini-3-pro")
                || thinking_level != Some(ThinkingLevel::Medium))
        {
            part_b_regressed_events.push((model_id, thinking_level));
        }
    }
    assert!(
        part_b_regressed_events.is_empty(),
        "P1-R11-04: zero late-notification regression events allowed during active background: {part_b_regressed_events:?}"
    );
    assert!(
        late_step1_rx.try_recv().is_err(),
        "P1-R11-04: delayed step-1 notification MUST NEVER have been armed/sent because live RPCs were skipped"
    );
    assert!(
        shared_state.lock().unwrap().set_config_calls.is_empty(),
        "P1-R11-04: local update during active background MUST send 0 live session/set_config_option RPCs, got {:?}",
        shared_state.lock().unwrap().set_config_calls
    );
    assert!(
        handle.test_has_live_agy_client(&tid),
        "P1-R10-05/P1-R11-04: local multi-step update MUST NOT kill/recycle client while background task runs"
    );
    assert_eq!(
        handle.test_agy_background_counts(&tid).0,
        1,
        "P1-R10-05/P1-R11-04: active background task tracker MUST remain intact on local update"
    );
    let meta_b = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_b.model_id.as_deref(),
        Some("gemini-3-pro"),
        "P1-R11-04: SQLite model_id MUST stay gemini-3-pro"
    );
    assert_eq!(
        meta_b.thinking_level,
        Some(ThinkingLevel::Medium),
        "P1-R11-04: SQLite thinking_level MUST stay Medium and never be overwritten by late step-1 notification"
    );
    assert!(
        handle.test_is_agy_pending_recycle(&tid),
        "P1-R12-03: skipped local live config update while background active MUST mark agy_pending_recycle_threads"
    );

    // Part C (P1-R12-03 Path A): Once the background task finishes, the next prompt MUST
    // automatically recycle the stale client first, cold-resume cleanly to SQLite's `Pro+Medium`,
    // execute `session/prompt` on `Pro+Medium`, and NEVER let any delayed step-1 notification
    // regress SQLite `thinking_level` back to `High`.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live mock pipe writer");
        let kill_notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-local-bg-kill-1",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-1")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_notif).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let bg_clear_deadline = Instant::now() + Duration::from_secs(4);
    while handle.test_agy_background_counts(&tid) != (0, 0, false)
        && Instant::now() < bg_clear_deadline
    {
        let _ = handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(
        handle.test_agy_background_counts(&tid),
        (0, 0, false),
        "P1-R12-03(a): background task & wake observer must be settled before next prompt"
    );
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let loads_before_part_c = shared_state.lock().unwrap().session_load_count;
    delay_step1_and_emit_mode.store(true, Ordering::Release);

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "send after bg ends to apply deferred Pro+Medium".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    let _ = late_step1_rx.recv_timeout(Duration::from_millis(500));
    let mut part_c_regressed = Vec::new();
    let part_c_wait = Instant::now() + Duration::from_millis(350);
    while Instant::now() < part_c_wait {
        if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(60))
            && let CoreEvent::ThreadConfigUpdated {
                thread_id,
                model_id,
                thinking_level,
            } = seq.event
            && thread_id == tid
            && (model_id.as_deref() != Some("gemini-3-pro")
                || thinking_level != Some(ThinkingLevel::Medium))
        {
            part_c_regressed.push((model_id, thinking_level));
        }
    }
    assert!(
        part_c_regressed.is_empty(),
        "P1-R12-03(a): zero delayed step-1 notifications may regress Pro+Medium back to High: {part_c_regressed:?}"
    );
    assert!(
        !handle.test_is_agy_pending_recycle(&tid),
        "P1-R12-03(a): pending recycle flag must be cleared after clean cold-resume"
    );
    {
        let st = shared_state.lock().unwrap();
        assert!(
            st.session_load_count > loads_before_part_c,
            "P1-R12-03(a): stale client must be recycled and cold-resumed via session/load"
        );
        assert_eq!(
            st.prompt_configs.last(),
            Some(&("gemini-3-pro".to_string(), "medium".to_string())),
            "P1-R12-03(a): real ACP prompt must execute with SQLite target Pro+Medium"
        );
    }
    let meta_c = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_c.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(
        meta_c.thinking_level,
        Some(ThinkingLevel::Medium),
        "P1-R12-03(a): SQLite thinking_level MUST stay Medium (zero late step-1 write-back to High)"
    );
    assert_eq!(meta_c.native_session_id.as_deref(), Some(orig_sid.as_str()));

    // Part D (P1-R12-03 Path B): While a background task is active on the Gemini client, locally
    // switching SQLite to a different model family (`claude-sonnet-4`) and attempting to send a
    // prompt MUST refuse to kill the live Gemini client and preserve the background task intact.
    // Once the background task finishes, the next prompt cleanly performs the cross-family reset.
    shared_state.lock().unwrap().spawn_bg_on_next_prompt = true;
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "start bg task before cross-family switch".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Running { action_summary },
            ..
        } if thread_id == tid && action_summary.starts_with("后台监听中") => Some(()),
        _ => None,
    });
    assert_eq!(handle.test_agy_background_counts(&tid).0, 1);
    assert_eq!(
        handle.test_agy_live_opened_model_family(&tid).as_deref(),
        Some("gemini")
    );
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("claude-sonnet-4".into()),
            thinking_level: None,
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadConfigUpdated {
            thread_id,
            model_id,
            ..
        } if thread_id == tid && model_id.as_deref() == Some("claude-sonnet-4") => Some(()),
        _ => None,
    });
    assert!(handle.test_is_agy_pending_recycle(&tid));
    assert!(handle.test_has_live_agy_client(&tid));
    assert_eq!(handle.test_agy_background_counts(&tid).0, 1);

    let prompts_before_blocked = shared_state.lock().unwrap().prompt_configs.len();
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "cross-family prompt while bg active must be blocked".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let cross_family_err = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        cross_family_err.contains("后台") && cross_family_err.contains("跨模型族"),
        "P1-R12-03(b): expected explicit cross-family background guard error, got: {cross_family_err}"
    );
    assert!(
        handle.test_has_live_agy_client(&tid),
        "P1-R12-03(b): live Gemini client MUST NOT be force-killed while background task runs"
    );
    assert_eq!(
        handle.test_agy_live_opened_model_family(&tid).as_deref(),
        Some("gemini")
    );
    assert_eq!(
        handle.test_agy_background_counts(&tid).0,
        1,
        "P1-R12-03(b): active background task tracker MUST remain intact after blocked cross-family send"
    );
    assert!(
        shared_state.lock().unwrap().closed_sessions.is_empty(),
        "P1-R12-03(b): session/close MUST NOT be sent while background task runs"
    );
    assert_eq!(
        shared_state.lock().unwrap().prompt_configs.len(),
        prompts_before_blocked,
        "P1-R12-03(b): blocked cross-family send must not dispatch session/prompt"
    );
    let meta_d_blocked = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_d_blocked.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R12-03(b): native_session_id MUST remain intact while background task is active"
    );

    // Finish background task and verify cross-family reset now succeeds cleanly on next prompt.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live mock pipe writer for part D");
        let kill_notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-local-bg-kill-2",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-2")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_notif).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let bg_clear_deadline_2 = Instant::now() + Duration::from_secs(4);
    while handle.test_agy_background_counts(&tid) != (0, 0, false)
        && Instant::now() < bg_clear_deadline_2
    {
        let _ = handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(handle.test_agy_background_counts(&tid), (0, 0, false));
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "cross-family prompt after bg ends".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    let meta_d_after = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_ne!(
        meta_d_after.native_session_id.as_deref(),
        Some(orig_sid.as_str()),
        "P1-R12-03(b): after background ends, cross-family reset MUST allocate a fresh native session"
    );
    assert_eq!(
        handle.test_agy_live_opened_model_family(&tid).as_deref(),
        Some("claude")
    );
    assert_eq!(
        shared_state.lock().unwrap().prompt_configs.last(),
        Some(&("claude-sonnet-4".to_string(), "medium".to_string())),
        "P1-R12-03(b): prompt after cross-family reset must execute on claude-sonnet-4"
    );

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r11_01_deferred_default_mode_reset_error_rolls_back_without_false_commit() {
    let dir = wo211a_temp_dir("p1-r11-01-default-reset-err");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct R11ResetErrMockState {
        model: String,
        thought: String,
        mode: String,
        fail_default_mode_reset: bool,
        set_mode_calls: Vec<String>,
        set_config_calls: Vec<(String, String)>,
    }

    let sess_seq = Arc::new(AtomicU64::new(1));
    let shared_state = Arc::new(Mutex::new(R11ResetErrMockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        mode: "plan".to_string(),
        fail_default_mode_reset: false,
        set_mode_calls: Vec::new(),
        set_config_calls: Vec::new(),
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let seq = Arc::clone(&sess_seq);
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r11-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r11-01 s2c pipe");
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
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r11-01-mock", "version": "1.11.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let n = seq.fetch_add(1, Ordering::SeqCst);
                        let sid = format!("agy-r11-01-sess-{n}");
                        let (m, t, mode) = {
                            let st = state.lock().unwrap();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r11-01-loaded")
                            .to_string();
                        let (m, t, mode) = {
                            let st = state.lock().unwrap();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        let should_fail = {
                            let mut st = state.lock().unwrap();
                            st.set_mode_calls.push(mode.clone());
                            st.fail_default_mode_reset
                                && mode == crate::model::AGY_MODE_DEFAULT
                        };
                        if should_fail {
                            send(
                                &mut w,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32000,
                                        "message": "deferred default mode reset failed"
                                    }
                                }),
                            );
                        } else {
                            state.lock().unwrap().mode = mode;
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                            );
                        }
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.set_config_calls.push((cfg.to_string(), val.to_string()));
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&m, &t) }
                            }),
                        );
                    }
                    "session/prompt" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r11-01", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r11-01", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r11-01"), "sws-r11-01");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed plan session for r11-01".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("create seeded plan thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    let prev_mem_mode = server.handle.test_agy_current_mode(&tid);
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let journal_before = query_journal_event_types(&db, &tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.mode = "plan".to_string();
        st.fail_default_mode_reset = true;
        st.set_mode_calls.clear();
        st.set_config_calls.clear();
    }

    // Cold-resume into `dangerously-skip-permissions` when `session/load` reports `plan` with
    // zero bidirectional requests, and the deferred `session/set_mode("default")` returns a
    // JSON-RPC error: MUST fail explicitly, roll back, leave SQLite & memory untouched, and
    // emit ZERO `SessionModeUpdated` / `ThreadConfigUpdated` false-success events.
    let err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some(crate::model::AGY_MODE_DANGEROUSLY_SKIP_PERMISSIONS.into()),
        })
        .await
        .expect_err("deferred session/set_mode(default) error MUST NOT be swallowed")
    });
    assert_eq!(err.status_code, 400, "P1-R11-01: expected 400, got {err:?}");
    assert_eq!(err.code, "config_update_failed");
    assert!(
        err.message.contains("deferred default mode reset failed"),
        "P1-R11-01: error message should carry RPC error, got: {}",
        err.message
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R11-01: failed deferred default reset MUST roll back newly spawned cold-resume client"
    );

    let mut spurious_events = Vec::new();
    let drain_until = Instant::now() + Duration::from_millis(250);
    while Instant::now() < drain_until {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                    spurious_events.push(format!("SessionModeUpdated({mode_id})"));
                }
                CoreEvent::ThreadConfigUpdated { thread_id, .. } if thread_id == tid => {
                    spurious_events.push("ThreadConfigUpdated".to_string());
                }
                _ => {}
            }
        }
    }
    assert!(
        spurious_events.is_empty(),
        "P1-R11-01: MUST emit 0 false-success events after deferred default reset error: {spurious_events:?}"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(
            st.set_mode_calls,
            vec!["default".to_string()],
            "P1-R11-01: must abort right after session/set_mode(default) fails"
        );
        assert!(
            st.set_config_calls.is_empty(),
            "P1-R11-01: must NOT proceed to session/set_config_option after default reset fails: {:?}",
            st.set_config_calls
        );
    }
    assert_eq!(
        server.handle.test_agy_current_mode(&tid),
        prev_mem_mode,
        "P1-R11-01: in-memory mode snapshot MUST remain unchanged"
    );
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.permission_mode.as_deref(), Some("plan"));
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(query_journal_event_types(&db, &tid), journal_before);

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r11_02_mid_flight_background_409_preserves_reused_client_and_trackers() {
    let dir = wo211a_temp_dir("p1-r11-02-midflight-bg-409-keepalive");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct SwitchableNativeReader {
        running: Arc<AtomicBool>,
    }

    impl crate::harness::agy_background::AgyNativeStateReader for SwitchableNativeReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            if self.running.load(Ordering::Acquire) {
                crate::harness::agy_background::AgyNativeStatus::Running
            } else {
                crate::harness::agy_background::AgyNativeStatus::Idle
            }
        }

        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }

        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }

        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }

        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    #[derive(Default)]
    struct R11MidflightBgMockState {
        model: String,
        thought: String,
        sid: String,
        arm_midflight_bg: bool,
        closed_sessions: Vec<String>,
        session_load_count: usize,
        prompt_configs: Vec<(String, String)>,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let native_running = Arc::new(AtomicBool::new(false));
    let reader: Arc<dyn crate::harness::agy_background::AgyNativeStateReader> =
        Arc::new(SwitchableNativeReader {
            running: Arc::clone(&native_running),
        });
    let shared_state = Arc::new(Mutex::new(R11MidflightBgMockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        sid: String::new(),
        arm_midflight_bg: false,
        closed_sessions: Vec::new(),
        session_load_count: 0,
        prompt_configs: Vec::new(),
        active_writer: None,
    }));

    let state_ref = Arc::clone(&shared_state);
    let native_running_ref = Arc::clone(&native_running);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let native_flag = Arc::clone(&native_running_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r11-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r11-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r11-02-mock", "version": "1.11.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let sid = "agy-r11-02-reused-sess-1".to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r11-02-reused-sess-1")
                            .to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.session_load_count += 1;
                            st.sid = req_sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid, trigger_bg) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            let trigger = cfg == "thought_level" && st.arm_midflight_bg;
                            if trigger {
                                st.arm_midflight_bg = false;
                            }
                            (st.model.clone(), st.thought.clone(), st.sid.clone(), trigger)
                        };
                        if trigger_bg {
                            // Native session transitions to RUNNING mid-flight during step 2, and
                            // emits an idle background task + wake thought on the live reused client.
                            native_flag.store(true, Ordering::Release);
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": "tc-r11-02-bg",
                                            "name": "run_command",
                                            "kind": "execute",
                                            "status": "completed",
                                            "rawInput": { "CommandLine": "cargo test --bg" },
                                            "rawOutput": format!(
                                                "Tool is running as a background task with task id: {sid}/task-1"
                                            )
                                        }
                                    }
                                }),
                            );
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "agent_thought_chunk",
                                            "content": { "type": "text", "text": "background monitor active" }
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&m, &t) }
                            }),
                        );
                    }
                    "session/close" => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(params["sessionId"].as_str().unwrap_or("").to_string());
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    "session/prompt" => {
                        {
                            let mut st = state.lock().unwrap();
                            let m = st.model.clone();
                            let t = st.thought.clone();
                            st.prompt_configs.push((m, t));
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r11-02");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r11-02.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_agy_wake_poll_interval(Duration::from_millis(50))
        .with_agy_wake_expect_timeout(Duration::from_millis(120))
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(reader),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r11-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r11-02"), "sws-r11-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed hot reused session for r11-02".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create hot agy thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));
    let orig_sid = server
        .handle
        .test_agy_session_id(&tid)
        .expect("live reused session id");
    assert_eq!(server.handle.test_agy_background_counts(&tid), (0, 0, false));

    // Arm mid-flight background transition during the two-step RPC.
    shared_state.lock().unwrap().arm_midflight_bg = true;
    let err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("mid-flight background activity MUST reject multi-step commit with 409")
    });
    assert_eq!(err.status_code, 409, "P1-R11-02: expected 409, got {err:?}");
    assert_eq!(err.code, "config_update_failed");

    // Reused client MUST remain 100% alive (never killed by shutdown_agy_client_for_permission_restart).
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R11-02: reused ACP client MUST survive mid-flight background 409"
    );
    assert_eq!(
        server.handle.test_agy_session_id(&tid).as_deref(),
        Some(orig_sid.as_str()),
        "P1-R11-02: reused session id must remain bound to the intact client"
    );
    assert!(shared_state.lock().unwrap().closed_sessions.is_empty());

    // Wait for the surviving reused client's event loop to process the mid-flight background
    // tool_call and wake thought, proving background tracker and wake observer stayed alive.
    let bg_deadline = Instant::now() + Duration::from_secs(3);
    let mut bg_counts = server.handle.test_agy_background_counts(&tid);
    while bg_counts != (1, 0, true) && Instant::now() < bg_deadline {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
        bg_counts = server.handle.test_agy_background_counts(&tid);
    }
    assert_eq!(
        bg_counts,
        (1, 0, true),
        "P1-R11-02: surviving reused client MUST keep detached background task tracker & wake observer intact"
    );

    // SQLite and restored in-memory config snapshot MUST stay at pre-request Pro + Medium.
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta.permission_mode.as_deref(), Some("default"));
    let opts = server
        .handle
        .test_agy_config_options(&tid)
        .expect("restored in-memory config options");
    assert_eq!(
        opts.iter()
            .find(|o| o.id == "model")
            .map(|o| o.current_value.as_str()),
        Some("gemini-3-pro")
    );
    assert_eq!(
        opts.iter()
            .find(|o| o.id == "thought_level")
            .map(|o| o.current_value.as_str()),
        Some("medium")
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R12-01: 409 keepalive after live ACP mutation MUST mark agy_pending_recycle_threads"
    );

    // P1-R12-01 (a): A late `config_option_update` carrying the rejected `Flash+High` config
    // from the surviving dirty client MUST be ignored (no SQLite overwrite, no dirty catalog).
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("surviving dirty client writer");
        let late_rejected = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-flash", "high")
                }
            }
        });
        let s = serde_json::to_string(&late_rejected).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let mut dirty_cfg_events = Vec::new();
    let late_wait = Instant::now() + Duration::from_millis(250);
    while Instant::now() < late_wait {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50))
            && let CoreEvent::ThreadConfigUpdated {
                thread_id,
                model_id,
                thinking_level,
            } = seq.event
            && thread_id == tid
        {
            dirty_cfg_events.push((model_id, thinking_level));
        }
    }
    assert!(
        dirty_cfg_events.is_empty(),
        "P1-R12-01(a): late rejected ConfigUpdate MUST NOT emit ThreadConfigUpdated: {dirty_cfg_events:?}"
    );
    let meta_after_late = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_after_late.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_late.thinking_level, Some(ThinkingLevel::Medium));

    // P1-R12-01 (c): Attempting to send a prompt while background work is still active on the
    // dirty pending-recycle client MUST be rejected with 409 instead of silently executing with
    // the rejected `Flash+High` config via cached `already_selected`.
    let prompts_before_dirty_send = shared_state.lock().unwrap().prompt_configs.len();
    let dirty_send_err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "must reject send while dirty client runs background".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect_err("P1-R12-01(c): remote thread_send on dirty background-active client must return 409")
    });
    assert_eq!(
        dirty_send_err.status_code, 409,
        "P1-R12-01(c): expected 409, got {dirty_send_err:?}"
    );
    assert_eq!(
        shared_state.lock().unwrap().prompt_configs.len(),
        prompts_before_dirty_send,
        "P1-R12-01(c): rejected send MUST NOT dispatch session/prompt on dirty client"
    );

    // P1-R12-01 (b): Finish background work -> dirty client is safely recycled, and the next
    // prompt cleanly cold-resumes and executes with `Pro+Medium` (NEVER the rejected `Flash+High`).
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("surviving dirty client writer");
        let kill_bg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-r11-02-bg-kill",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-1")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_bg).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    native_running.store(false, Ordering::Release);
    let recycle_deadline = Instant::now() + Duration::from_secs(4);
    while server.handle.test_is_agy_pending_recycle(&tid) && Instant::now() < recycle_deadline {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(
        !server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R12-01(b): dirty client MUST be recycled once background becomes idle"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R12-01(b): idle dirty client must be removed before clean cold-resume"
    );
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "next prompt after bg idle must run on Pro+Medium".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("P1-R12-01(b): send after dirty client recycle must succeed")
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    {
        let st = shared_state.lock().unwrap();
        assert!(
            st.session_load_count >= 1,
            "P1-R12-01(b): next prompt must cold-resume via session/load after recycling dirty client"
        );
        assert_eq!(
            st.prompt_configs.last(),
            Some(&("gemini-3-pro".to_string(), "medium".to_string())),
            "P1-R12-01(b): real ACP process MUST receive committed Pro+Medium instead of rejected Flash+High"
        );
    }
    let meta_final = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_final.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_final.thinking_level, Some(ThinkingLevel::Medium));
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r11_03_recycle_joins_reader_before_final_drain_captures_last_window_mode() {
    let dir = wo211a_temp_dir("p1-r11-03-join-reader-final-drain");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    #[derive(Default)]
    struct R11LastWindowMockState {
        model: String,
        thought: String,
        sid: String,
        emit_last_window_on_eof: bool,
    }

    let shared_state = Arc::new(Mutex::new(R11LastWindowMockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        sid: String::new(),
        emit_last_window_on_eof: false,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r11-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r11-03 s2c pipe");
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
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r11-03-mock", "version": "1.11.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let sid = "agy-r11-03-sess-1".to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                            } else if cfg == "thought_level" {
                                st.thought = val.to_string();
                            }
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &mut w,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&m, &t) }
                            }),
                        );
                    }
                    "session/prompt" => send(
                        &mut w,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &mut w,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }

            // Strictly AFTER client closes stdin (i.e. strictly AFTER pre-shutdown `try_recv`
            // has already finished and shutdown is underway), emit a last-window stale step-1
            // `config_option_update` AND a last-window independent `current_mode_update("plan")`
            // right before closing stdout!
            let (emit_eof, sid) = {
                let mut st = state.lock().unwrap();
                let flag = st.emit_last_window_on_eof;
                st.emit_last_window_on_eof = false;
                (flag, st.sid.clone())
            };
            if emit_eof {
                send(
                    &mut w,
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "config_option_update",
                                "configOptions": make_opts("gemini-3-flash", "medium")
                            }
                        }
                    }),
                );
                send(
                    &mut w,
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "current_mode_update",
                                "currentModeId": "plan"
                            }
                        }
                    }),
                );
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let server = spawn_peer_node_with_factories(&dir, "srv-r11-03", None, Some(factory));
    let client = spawn_peer_node(&dir, "cli-r11-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r11-03"), "sws-r11-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed hot session for r11-03".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create seeded thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));

    shared_state.lock().unwrap().emit_last_window_on_eof = true;
    let resp = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("multi-step update with last-window mode update must succeed")
    });
    assert_eq!(resp.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(resp.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(
        resp.permission_mode.as_deref(),
        Some("plan"),
        "P1-R11-03: last-window current_mode_update(plan) MUST be consumed after reader join"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R11-03: idle client must be recycled cleanly"
    );

    let mut saw_mode_plan = false;
    let mut spurious_disconnect_or_error = Vec::new();
    let drain_until = Instant::now() + Duration::from_millis(250);
    while Instant::now() < drain_until {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::SessionModeUpdated { thread_id, mode_id }
                    if thread_id == tid && mode_id == "plan" =>
                {
                    saw_mode_plan = true;
                }
                CoreEvent::Error { operation, message } => {
                    spurious_disconnect_or_error.push(format!("Error({operation}: {message})"));
                }
                CoreEvent::NativeSessionUpdated {
                    thread_id,
                    native_session_id: None,
                } if thread_id == tid => {
                    spurious_disconnect_or_error.push("NativeSessionCleared".to_string());
                }
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid
                    && (model_id.as_deref() != Some("gemini-3-flash")
                        || thinking_level != Some(ThinkingLevel::High)) =>
                {
                    spurious_disconnect_or_error
                        .push(format!("RegressedConfig({model_id:?}, {thinking_level:?})"));
                }
                CoreEvent::TranscriptItemAppended { thread_id, item } if thread_id == tid => {
                    if let TranscriptItem::SystemNotice { content, .. } = item.item
                        && (content.contains("断开")
                            || content.contains("TransportClosed")
                            || content.contains("关闭"))
                    {
                        spurious_disconnect_or_error.push(format!("DisconnectNotice({content})"));
                    }
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_mode_plan,
        "P1-R11-03: MUST emit SessionModeUpdated('plan') from post-join final drain"
    );
    assert!(
        spurious_disconnect_or_error.is_empty(),
        "P1-R11-03: graceful recycle MUST NOT emit spurious disconnect errors or config regressions: {spurious_disconnect_or_error:?}"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan")
    );
    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.permission_mode.as_deref(), Some("plan"));
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::High));
    assert!(meta.native_session_id.is_some());

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r12_02_live_rpc_failure_preserves_reused_client_when_bg_becomes_active() {
    let dir = wo211a_temp_dir("p1-r12-02-rpc-fail-bg-keepalive");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R12SwitchableNativeReader {
        running: Arc<AtomicBool>,
    }

    impl crate::harness::agy_background::AgyNativeStateReader for R12SwitchableNativeReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            if self.running.load(Ordering::Acquire) {
                crate::harness::agy_background::AgyNativeStatus::Running
            } else {
                crate::harness::agy_background::AgyNativeStatus::Idle
            }
        }

        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }

        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }

        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }

        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Step2FailureMode {
        None,
        JsonRpcErrorWithBg,
        ModelDriftCatalogWithBg,
    }

    struct R12RpcFailMockState {
        model: String,
        thought: String,
        sid: String,
        failure_mode: Step2FailureMode,
        bg_task_seq: usize,
        closed_sessions: Vec<String>,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let native_running = Arc::new(AtomicBool::new(false));
    let reader: Arc<dyn crate::harness::agy_background::AgyNativeStateReader> =
        Arc::new(R12SwitchableNativeReader {
            running: Arc::clone(&native_running),
        });
    let shared_state = Arc::new(Mutex::new(R12RpcFailMockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        sid: String::new(),
        failure_mode: Step2FailureMode::None,
        bg_task_seq: 0,
        closed_sessions: Vec::new(),
        active_writer: None,
    }));

    let state_ref = Arc::clone(&shared_state);
    let native_running_ref = Arc::clone(&native_running);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let native_flag = Arc::clone(&native_running_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r12-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r12-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r12-02-mock", "version": "1.12.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let sid = "agy-r12-02-reused-sess-1".to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r12-02-reused-sess-1")
                            .to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.sid = req_sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid, fail_mode, bg_seq) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                                (
                                    st.model.clone(),
                                    st.thought.clone(),
                                    st.sid.clone(),
                                    Step2FailureMode::None,
                                    0,
                                )
                            } else {
                                let mode = st.failure_mode;
                                st.failure_mode = Step2FailureMode::None;
                                if mode == Step2FailureMode::None {
                                    st.thought = val.to_string();
                                    (
                                        st.model.clone(),
                                        st.thought.clone(),
                                        st.sid.clone(),
                                        Step2FailureMode::None,
                                        0,
                                    )
                                } else {
                                    st.bg_task_seq += 1;
                                    (
                                        st.model.clone(),
                                        st.thought.clone(),
                                        st.sid.clone(),
                                        mode,
                                        st.bg_task_seq,
                                    )
                                }
                            }
                        };
                        match fail_mode {
                            Step2FailureMode::None => send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts(&m, &t) }
                                }),
                            ),
                            Step2FailureMode::JsonRpcErrorWithBg
                            | Step2FailureMode::ModelDriftCatalogWithBg => {
                                native_flag.store(true, Ordering::Release);
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": sid,
                                            "update": {
                                                "sessionUpdate": "tool_call",
                                                "toolCallId": format!("tc-r12-02-bg-{bg_seq}"),
                                                "name": "run_command",
                                                "kind": "execute",
                                                "status": "completed",
                                                "rawInput": { "CommandLine": "cargo test --bg" },
                                                "rawOutput": format!(
                                                    "Tool is running as a background task with task id: {sid}/task-{bg_seq}"
                                                )
                                            }
                                        }
                                    }),
                                );
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": sid,
                                            "update": {
                                                "sessionUpdate": "agent_thought_chunk",
                                                "content": { "type": "text", "text": "bg active during step2 failure" }
                                            }
                                        }
                                    }),
                                );
                                if fail_mode == Step2FailureMode::JsonRpcErrorWithBg {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "error": {
                                                "code": -32000,
                                                "message": "thought_level switch rejected mid-flight"
                                            }
                                        }),
                                    );
                                } else {
                                    // Return a mismatched current model (`gemini-3-pro` instead of
                                    // requested `gemini-3-flash`) to trigger model confirmation error.
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": { "configOptions": make_opts("gemini-3-pro", "high") }
                                        }),
                                    );
                                }
                            }
                        }
                    }
                    "session/close" => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(params["sessionId"].as_str().unwrap_or("").to_string());
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    "session/prompt" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r12-02");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r12-02.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_agy_wake_poll_interval(Duration::from_millis(50))
        .with_agy_wake_expect_timeout(Duration::from_millis(120))
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(reader),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r12-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r12-02"), "sws-r12-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed hot reused session for r12-02".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create hot agy thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(80)).is_some() {}
    let orig_sid = server
        .handle
        .test_agy_session_id(&tid)
        .expect("live reused session id");
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // Case A: Step 1 (`model=gemini-3-flash`) succeeds, Step 2 (`thought_level=high`) encounters
    // active background activity AND returns a JSON-RPC error.
    shared_state.lock().unwrap().failure_mode = Step2FailureMode::JsonRpcErrorWithBg;
    let err_a = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("step 2 JSON-RPC error must fail update_thread_config")
    });
    assert_eq!(err_a.status_code, 400);
    assert_eq!(err_a.code, "config_update_failed");
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R12-02(A): reused client MUST survive step-2 JSON-RPC failure when background became active"
    );
    assert_eq!(
        server.handle.test_agy_session_id(&tid).as_deref(),
        Some(orig_sid.as_str())
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R12-02(A): thread MUST be marked in agy_pending_recycle_threads"
    );
    assert!(shared_state.lock().unwrap().closed_sessions.is_empty());

    let bg_deadline_a = Instant::now() + Duration::from_secs(3);
    while server.handle.test_agy_background_counts(&tid) != (1, 0, true)
        && Instant::now() < bg_deadline_a
    {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(
        server.handle.test_agy_background_counts(&tid),
        (1, 0, true),
        "P1-R12-02(A): background task tracker & wake observer MUST stay 100% alive"
    );

    // Late ConfigUpdate from step 1 (`Flash+Medium`) MUST NOT overwrite SQLite.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer case A");
        let late = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-flash", "medium")
                }
            }
        });
        let s = serde_json::to_string(&late).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let wait_a = Instant::now() + Duration::from_millis(200);
    while Instant::now() < wait_a {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    let meta_a = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_a.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_a.thinking_level, Some(ThinkingLevel::Medium));

    // Settle Case A background task so client recycles cleanly, then cold-resume a clean reused
    // client for Case B (model confirmation mismatch catalog returned during step 2).
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer case A kill");
        let kill_bg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-r12-02-bg-kill-1",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-1")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_bg).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    native_running.store(false, Ordering::Release);
    let settle_a = Instant::now() + Duration::from_secs(4);
    while server.handle.test_is_agy_pending_recycle(&tid) && Instant::now() < settle_a {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    {
        let mut st = shared_state.lock().unwrap();
        st.model = "gemini-3-pro".to_string();
        st.thought = "medium".to_string();
    }
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "re-warm clean reused client for Case B".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("re-warm client")
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));

    // Case B: Step 1 (`model=gemini-3-flash`) succeeds, Step 2 (`thought_level=high`) encounters
    // active background activity AND returns a mismatched model (`gemini-3-pro`) catalog.
    shared_state.lock().unwrap().failure_mode = Step2FailureMode::ModelDriftCatalogWithBg;
    let err_b = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("step 2 model-drift catalog must fail update_thread_config")
    });
    assert_eq!(err_b.status_code, 400);
    assert_eq!(err_b.code, "config_update_failed");
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R12-02(B): reused client MUST survive model-drift confirmation failure when background became active"
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R12-02(B): thread MUST be marked in agy_pending_recycle_threads"
    );
    assert!(shared_state.lock().unwrap().closed_sessions.is_empty());

    let bg_deadline_b = Instant::now() + Duration::from_secs(3);
    while server.handle.test_agy_background_counts(&tid) != (1, 0, true)
        && Instant::now() < bg_deadline_b
    {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(
        server.handle.test_agy_background_counts(&tid),
        (1, 0, true),
        "P1-R12-02(B): background task tracker & wake observer MUST stay 100% alive"
    );

    // Late dirty ConfigUpdate (`Flash+High`) MUST NOT overwrite SQLite.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer case B");
        let late = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-flash", "high")
                }
            }
        });
        let s = serde_json::to_string(&late).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let wait_b = Instant::now() + Duration::from_millis(200);
    while Instant::now() < wait_b {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    let meta_b = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta_b.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_b.thinking_level, Some(ThinkingLevel::Medium));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r13_01_second_cold_resume_verifies_explicit_model_and_thinking() {
    let dir = wo211a_temp_dir("p1-r13-01-second-cold-resume-verify");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("r13-01.sqlite");

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SecondLoadMode {
        ConflictModelAndThinking,
        ConflictThinkingOnly,
        EmptyCatalogCompat,
    }

    struct R1301MockState {
        load_count: usize,
        prompt_count: usize,
        second_load_mode: SecondLoadMode,
        in_cycle_load_idx: usize,
    }

    let shared_state = Arc::new(Mutex::new(R1301MockState {
        load_count: 0,
        prompt_count: 0,
        second_load_mode: SecondLoadMode::ConflictModelAndThinking,
        in_cycle_load_idx: 0,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r13-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r13-01 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut local_model = "gemini-3-pro".to_string();
            let mut local_thought = "medium".to_string();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r13-01-mock", "version": "1.13.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        local_model = "gemini-3-pro".to_string();
                        local_thought = "medium".to_string();
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": "agy-r13-01-sess-1",
                                    "models": {
                                        "currentModelId": local_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&local_model, &local_thought)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r13-01-sess-1")
                            .to_string();
                        let (idx, mode) = {
                            let mut st = state.lock().unwrap();
                            st.load_count += 1;
                            st.in_cycle_load_idx += 1;
                            (st.in_cycle_load_idx, st.second_load_mode)
                        };
                        if idx == 1 {
                            // First cold resume reports stale `Flash + High` so `dispatch_agy_prompt`
                            // must run two-step overrides (`Pro` + `Medium`) and recycle.
                            local_model = "gemini-3-flash".to_string();
                            local_thought = "high".to_string();
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": req_sid,
                                        "models": {
                                            "currentModelId": local_model,
                                            "availableModels": [
                                                { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                            ]
                                        },
                                        "modes": {
                                            "currentModeId": "default",
                                            "availableModes": [
                                                { "id": "default", "name": "Default" },
                                                { "id": "plan", "name": "Plan" }
                                            ]
                                        },
                                        "configOptions": make_opts(&local_model, &local_thought)
                                    }
                                }),
                            );
                        } else {
                            // Second cold resume after pre-send multi-step recycle.
                            match mode {
                                SecondLoadMode::ConflictModelAndThinking => {
                                    local_model = "gemini-3-flash".to_string();
                                    local_thought = "high".to_string();
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": {
                                                "sessionId": req_sid,
                                                "models": {
                                                    "currentModelId": local_model,
                                                    "availableModels": [
                                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                        { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                                    ]
                                                },
                                                "modes": { "currentModeId": "default" },
                                                "configOptions": make_opts(&local_model, &local_thought)
                                            }
                                        }),
                                    );
                                }
                                SecondLoadMode::ConflictThinkingOnly => {
                                    local_model = "gemini-3-pro".to_string();
                                    local_thought = "high".to_string();
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": {
                                                "sessionId": req_sid,
                                                "models": {
                                                    "currentModelId": local_model,
                                                    "availableModels": [
                                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                        { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                                    ]
                                                },
                                                "modes": { "currentModeId": "default" },
                                                "configOptions": make_opts(&local_model, &local_thought)
                                            }
                                        }),
                                    );
                                }
                                SecondLoadMode::EmptyCatalogCompat => {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": {
                                                "sessionId": req_sid,
                                                "modes": { "currentModeId": "default" },
                                                "configOptions": []
                                            }
                                        }),
                                    );
                                }
                            }
                        }
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        if cfg == "model" {
                            local_model = val.to_string();
                        } else if cfg == "thought_level" {
                            local_thought = val.to_string();
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&local_model, &local_thought) }
                            }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    struct R1301IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1301IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1301IdleReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    // Seed thread with committed SQLite config `Pro + Medium` and bound `native_session_id`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed r13-01".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let db = WorkbenchDb::open(&db_path).expect("open db");

    // Case A: Second `session/load` explicitly returns `Flash + High` conflicting with SQLite
    // target `Pro + Medium` -> MUST reject cleanly and send 0 `session/prompt` calls.
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.second_load_mode = SecondLoadMode::ConflictModelAndThinking;
        st.in_cycle_load_idx = 0;
        st.prompt_count = 0;
        st.load_count = 0;
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "case A conflicting model+thinking".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_a = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_a.contains("gemini-3-flash") && err_a.contains("gemini-3-pro"),
        "P1-R13-01(A): expected explicit model conflict diagnostic, got: {err_a}"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2, "P1-R13-01(A): expected 2 session/load calls");
        assert_eq!(
            st.prompt_count, 0,
            "P1-R13-01(A): conflicting second cold resume MUST dispatch 0 session/prompt calls"
        );
    }
    let meta_a = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_a.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_a.thinking_level, Some(ThinkingLevel::Medium));
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Case B: Second `session/load` returns matching model `Pro` but conflicting thinking `High`
    // vs target `Medium` -> MUST reject cleanly with 0 `session/prompt` calls.
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.second_load_mode = SecondLoadMode::ConflictThinkingOnly;
        st.in_cycle_load_idx = 0;
        st.prompt_count = 0;
        st.load_count = 0;
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "case B conflicting thinking".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_b = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_b.contains("high") && err_b.contains("medium"),
        "P1-R13-01(B): expected explicit thinking conflict diagnostic, got: {err_b}"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(
            st.prompt_count, 0,
            "P1-R13-01(B): thinking conflict on second cold resume MUST dispatch 0 session/prompt calls"
        );
    }
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Case C: Empty-catalog compatibility — second `session/load` omits both `configOptions` and
    // `currentModelId` -> MUST proceed and dispatch `session/prompt` normally.
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.second_load_mode = SecondLoadMode::EmptyCatalogCompat;
        st.in_cycle_load_idx = 0;
        st.prompt_count = 0;
        st.load_count = 0;
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "case C empty catalog compat".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(
            st.prompt_count, 1,
            "P1-R13-01(C): empty catalog on second cold resume must remain compatible and dispatch prompt"
        );
    }

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r13_02_recycle_failure_marks_pending_and_blocks_pre_send_prompt() {
    let dir = wo211a_temp_dir("p1-r13-02-recycle-failure-paths");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R1302IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1302IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    struct R1302MockState {
        model: String,
        thought: String,
        mode: String,
        sid: String,
        inject_bg_on_thought_rpc: bool,
        load_returns_stale_flash_high: bool,
        bg_seq: usize,
        prompt_count: usize,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let shared_state = Arc::new(Mutex::new(R1302MockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        mode: "default".to_string(),
        sid: String::new(),
        inject_bg_on_thought_rpc: false,
        load_returns_stale_flash_high: false,
        bg_seq: 0,
        prompt_count: 0,
        active_writer: None,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r13-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r13-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r13-02-mock", "version": "1.13.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let sid = "agy-r13-02-sess-1".to_string();
                        let (m, t, mode) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r13-02-sess-1")
                            .to_string();
                        let (m, t, mode) = {
                            let mut st = state.lock().unwrap();
                            st.sid = req_sid.clone();
                            if st.load_returns_stale_flash_high {
                                st.load_returns_stale_flash_high = false;
                                st.model = "gemini-3-flash".to_string();
                                st.thought = "high".to_string();
                            }
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let next_mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        state.lock().unwrap().mode = next_mode;
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid, inject_bg_seq) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                                (st.model.clone(), st.thought.clone(), st.sid.clone(), None)
                            } else {
                                st.thought = val.to_string();
                                let seq = if st.inject_bg_on_thought_rpc {
                                    st.inject_bg_on_thought_rpc = false;
                                    st.bg_seq += 1;
                                    Some(st.bg_seq)
                                } else {
                                    None
                                };
                                (st.model.clone(), st.thought.clone(), st.sid.clone(), seq)
                            }
                        };
                        if let Some(bg_seq) = inject_bg_seq {
                            // Emit a background task event into the pipe BEFORE the step-2 RPC
                            // response so post-step-2 recycle drains it, sees active background
                            // work, arms the wake observer, and refuses to recycle.
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": format!("tc-r13-02-bg-{bg_seq}"),
                                            "name": "run_command",
                                            "kind": "execute",
                                            "status": "completed",
                                            "rawInput": { "CommandLine": "cargo test --bg" },
                                            "rawOutput": format!(
                                                "Tool is running as a background task with task id: {sid}/task-{bg_seq}"
                                            )
                                        }
                                    }
                                }),
                            );
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&m, &t) }
                            }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r13-02");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r13-02.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_agy_wake_poll_interval(Duration::from_millis(50))
        .with_agy_wake_expect_timeout(Duration::from_millis(200))
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1302IdleReader)),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r13-02", None);
    mutually_pair(&server, &client);
    let (ws_id, sws_id) = open_shared_workspace(&server, &dir.join("ws-r13-02"), "sws-r13-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed r13-02".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let orig_sid = server.handle.test_agy_session_id(&tid).expect("orig sid");
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    let send_kill_bg = |seq: usize| {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer for kill");
        let kill_notif = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("tc-r13-02-kill-{seq}"),
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-{seq}")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_notif).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    };

    // Path A: Pre-send multi-step adjustment recycle returns `false` because a background task
    // arrived mid-flight -> MUST mark pending recycle, return explicit Err, dispatch 0
    // `session/prompt`, and NEVER cancel the expected wake observer!
    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.load_returns_stale_flash_high = true;
        st.inject_bg_on_thought_rpc = true;
        st.prompt_count = 0;
    }
    server
        .handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "path A must abort when pre-send recycle fails".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_a = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_a.contains("回收"),
        "P1-R13-02(Path A): expected recycle-failure error, got: {err_a}"
    );
    assert_eq!(
        shared_state.lock().unwrap().prompt_count,
        0,
        "P1-R13-02(Path A): MUST NOT invoke session/prompt when pre-send recycle fails"
    );
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R13-02(Path A): live client with background task must remain alive"
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R13-02(Path A): thread MUST be marked pending recycle"
    );
    assert_eq!(
        server.handle.test_agy_background_counts(&tid),
        (1, 0, true),
        "P1-R13-02(Path A): background task tracker and expected wake observer MUST NOT be cancelled"
    );

    // Settle Path A background task so client recycles cleanly, then re-warm for Path B1.
    send_kill_bg(1);
    let settle_a = Instant::now() + Duration::from_secs(4);
    while server.handle.test_is_agy_pending_recycle(&tid) && Instant::now() < settle_a {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    {
        let mut st = shared_state.lock().unwrap();
        st.model = "gemini-3-pro".to_string();
        st.thought = "medium".to_string();
    }
    server
        .handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "re-warm for path B1".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));

    // Path B1 (`dispatch.rs`): Local multi-step config update commits to SQLite, then post-commit
    // recycle drains a queued background task and returns `false` -> MUST auto-mark pending recycle
    // so late step-1 ConfigUpdate cannot overwrite SQLite.
    shared_state.lock().unwrap().inject_bg_on_thought_rpc = true;
    server
        .handle
        .try_send(UiCommand::UpdateThreadConfig {
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadConfigUpdated {
            thread_id,
            model_id,
            thinking_level,
        } if thread_id == tid
            && model_id.as_deref() == Some("gemini-3-flash")
            && thinking_level == Some(ThinkingLevel::High) =>
        {
            Some(())
        }
        _ => None,
    });
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R13-02(Path B1): local post-commit recycle failure must keep background client alive"
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R13-02(Path B1): local post-commit recycle failure MUST mark agy_pending_recycle_threads"
    );
    // Late step-1 `Flash+Medium` ConfigUpdate must be ignored (no SQLite regression).
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer path B1");
        let late = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-flash", "medium")
                }
            }
        });
        let s = serde_json::to_string(&late).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let wait_b1 = Instant::now() + Duration::from_millis(200);
    while Instant::now() < wait_b1 {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    let meta_b1 = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_b1.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta_b1.thinking_level, Some(ThinkingLevel::High));

    // Settle Path B1 background task, then re-warm for Path B2 (`peer_rpc.rs`).
    send_kill_bg(2);
    let settle_b1 = Instant::now() + Duration::from_secs(4);
    while server.handle.test_is_agy_pending_recycle(&tid) && Instant::now() < settle_b1 {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    {
        let mut st = shared_state.lock().unwrap();
        st.model = "gemini-3-flash".to_string();
        st.thought = "high".to_string();
    }
    server
        .handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "re-warm for path B2".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));

    // Path B2 (`peer_rpc.rs`): Remote combined `plan + Pro + Medium` commits to SQLite, then
    // post-commit recycle drains a queued background task and returns `false` -> MUST auto-mark
    // pending recycle WITH `isolate_mode_updates = true` so neither late ConfigUpdate nor late
    // ModeUpdate can regress SQLite.
    shared_state.lock().unwrap().inject_bg_on_thought_rpc = true;
    let res_b2 = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("path B2 remote combined update must commit")
    });
    assert_eq!(res_b2.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(res_b2.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(res_b2.permission_mode.as_deref(), Some("plan"));
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R13-02(Path B2): remote post-commit recycle failure must keep background client alive"
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R13-02(Path B2): remote post-commit recycle failure MUST mark agy_pending_recycle_threads"
    );
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer path B2");
        let late_cfg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-pro", "high")
                }
            }
        });
        let late_mode = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": "default"
                }
            }
        });
        let mut w = writer.lock().unwrap();
        for payload in [late_cfg, late_mode] {
            let s = serde_json::to_string(&payload).unwrap();
            let _ = w.write_all(s.as_bytes());
            let _ = w.write_all(b"\n");
        }
        let _ = w.flush();
    }
    let mut leaked_mode_b2 = Vec::new();
    let wait_b2 = Instant::now() + Duration::from_millis(220);
    while Instant::now() < wait_b2 {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50))
            && let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            leaked_mode_b2.push(mode_id);
        }
    }
    assert!(
        leaked_mode_b2.is_empty(),
        "P1-R13-02(Path B2): late ModeUpdate must be isolated when mode was modified: {leaked_mode_b2:?}"
    );
    let meta_b2 = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_b2.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_b2.thinking_level, Some(ThinkingLevel::Medium));
    assert_eq!(meta_b2.permission_mode.as_deref(), Some("plan"));

    send_kill_bg(3);
    let settle_b2 = Instant::now() + Duration::from_secs(4);
    while server.handle.test_is_agy_pending_recycle(&tid) && Instant::now() < settle_b2 {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r13_03_queued_acp_events_prevent_reused_client_teardown_on_rpc_failure() {
    let dir = wo211a_temp_dir("p1-r13-03-queued-events-keepalive");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // Native reader NEVER reports Running (always Idle), proving keepalive comes strictly from
    // detecting unconsumed queued ACP events on the channel before teardown.
    struct R1303AlwaysIdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1303AlwaysIdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    struct R1303MockState {
        model: String,
        thought: String,
        sid: String,
        fail_step2_with_queued_bg: bool,
        closed_sessions: Vec<String>,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let shared_state = Arc::new(Mutex::new(R1303MockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        sid: String::new(),
        fail_step2_with_queued_bg: false,
        closed_sessions: Vec::new(),
        active_writer: None,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r13-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r13-03 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r13-03-mock", "version": "1.13.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let sid = "agy-r13-03-reused-sess-1".to_string();
                        let (m, t) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid, fail_with_bg) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                                (st.model.clone(), st.thought.clone(), st.sid.clone(), false)
                            } else if st.fail_step2_with_queued_bg {
                                st.fail_step2_with_queued_bg = false;
                                (st.model.clone(), st.thought.clone(), st.sid.clone(), true)
                            } else {
                                st.thought = val.to_string();
                                (st.model.clone(), st.thought.clone(), st.sid.clone(), false)
                            }
                        };
                        if fail_with_bg {
                            // Queue a background-task event on the channel BEFORE the step-2 error
                            // response without flipping any native running flag.
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": "tc-r13-03-queued-bg-1",
                                            "name": "run_command",
                                            "kind": "execute",
                                            "status": "completed",
                                            "rawInput": { "CommandLine": "cargo test --queued-bg" },
                                            "rawOutput": format!(
                                                "Tool is running as a background task with task id: {sid}/task-1"
                                            )
                                        }
                                    }
                                }),
                            );
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32000,
                                        "message": "step 2 thought_level failed while bg event queued"
                                    }
                                }),
                            );
                        } else {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts(&m, &t) }
                                }),
                            );
                        }
                    }
                    "session/close" => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(params["sessionId"].as_str().unwrap_or("").to_string());
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                    "session/prompt" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r13-03");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r13-03.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_agy_wake_poll_interval(Duration::from_millis(50))
        .with_agy_wake_expect_timeout(Duration::from_millis(120))
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1303AlwaysIdleReader)),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r13-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r13-03"), "sws-r13-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed hot reused session for r13-03".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create hot agy thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let orig_sid = server.handle.test_agy_session_id(&tid).expect("orig sid");
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    shared_state.lock().unwrap().fail_step2_with_queued_bg = true;
    let err = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("step 2 RPC error must fail update_thread_config")
    });
    assert_eq!(err.status_code, 400);
    assert_eq!(err.code, "config_update_failed");
    assert!(
        server.handle.test_has_live_agy_client(&tid),
        "P1-R13-03: reused client MUST NOT be torn down while unconsumed ACP events sit in the queue"
    );
    assert_eq!(
        server.handle.test_agy_session_id(&tid).as_deref(),
        Some(orig_sid.as_str())
    );
    assert!(
        server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R13-03: thread MUST be conservatively marked pending recycle"
    );
    assert!(shared_state.lock().unwrap().closed_sessions.is_empty());

    // Worker consumes the queued background-task event and recognizes active background work.
    let bg_deadline = Instant::now() + Duration::from_secs(3);
    while server.handle.test_agy_background_counts(&tid) != (1, 0, true)
        && Instant::now() < bg_deadline
    {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(
        server.handle.test_agy_background_counts(&tid),
        (1, 0, true),
        "P1-R13-03: queued background-task event MUST be consumed and tracked on the surviving client"
    );
    assert!(server.handle.test_has_live_agy_client(&tid));
    let meta = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));

    // Once background work finishes, `try_recycle_pending_agy_client_if_idle` safely recycles it.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer for kill");
        let kill_bg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-r13-03-bg-kill-1",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-1")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_bg).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let recycle_deadline = Instant::now() + Duration::from_secs(4);
    while (server.handle.test_is_agy_pending_recycle(&tid)
        || server.handle.test_has_live_agy_client(&tid))
        && Instant::now() < recycle_deadline
    {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(
        !server.handle.test_is_agy_pending_recycle(&tid),
        "P1-R13-03: pending recycle flag must clear once background work settles"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R13-03: dirty reused client must be safely recycled once background work finishes"
    );

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r13_04_pending_recycle_isolates_late_mode_update_only_when_mode_mutated() {
    let dir = wo211a_temp_dir("p1-r13-04-isolate-mode-updates");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R1304SwitchableReader {
        running: Arc<AtomicBool>,
    }
    impl crate::harness::agy_background::AgyNativeStateReader for R1304SwitchableReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            if self.running.load(Ordering::Acquire) {
                crate::harness::agy_background::AgyNativeStatus::Running
            } else {
                crate::harness::agy_background::AgyNativeStatus::Idle
            }
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum R1304Step2Action {
        Normal,
        TriggerBg409,
        TriggerBgRpcError,
    }

    struct R1304MockState {
        model: String,
        thought: String,
        mode: String,
        sid: String,
        step2_action: R1304Step2Action,
        fail_next_set_mode: bool,
        prompt_count: usize,
        bg_seq: usize,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let native_running = Arc::new(AtomicBool::new(false));
    let reader: Arc<dyn crate::harness::agy_background::AgyNativeStateReader> =
        Arc::new(R1304SwitchableReader {
            running: Arc::clone(&native_running),
        });
    let shared_state = Arc::new(Mutex::new(R1304MockState {
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        mode: "default".to_string(),
        sid: String::new(),
        step2_action: R1304Step2Action::Normal,
        fail_next_set_mode: false,
        prompt_count: 0,
        bg_seq: 0,
        active_writer: None,
    }));
    let state_ref = Arc::clone(&shared_state);
    let native_flag_ref = Arc::clone(&native_running);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let native_flag = Arc::clone(&native_flag_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r13-04 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r13-04 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r13-04-mock", "version": "1.13.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" | "session/load" => {
                        let sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r13-04-reused-sess-1")
                            .to_string();
                        let (m, t, mode) = {
                            let mut st = state.lock().unwrap();
                            st.sid = sid.clone();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let next_mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        let should_fail = {
                            let mut st = state.lock().unwrap();
                            let fail = st.fail_next_set_mode;
                            st.fail_next_set_mode = false;
                            if !fail {
                                st.mode = next_mode;
                            }
                            fail
                        };
                        if should_fail {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": {
                                        "code": -32000,
                                        "message": "injected session/set_mode restore failure"
                                    }
                                }),
                            );
                        } else {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                            );
                        }
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, sid, action, bg_seq) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                                (
                                    st.model.clone(),
                                    st.thought.clone(),
                                    st.sid.clone(),
                                    R1304Step2Action::Normal,
                                    0,
                                )
                            } else {
                                let act = st.step2_action;
                                st.step2_action = R1304Step2Action::Normal;
                                if act != R1304Step2Action::TriggerBgRpcError {
                                    st.thought = val.to_string();
                                }
                                let seq = if act != R1304Step2Action::Normal {
                                    st.bg_seq += 1;
                                    st.bg_seq
                                } else {
                                    0
                                };
                                (st.model.clone(), st.thought.clone(), st.sid.clone(), act, seq)
                            }
                        };
                        match action {
                            R1304Step2Action::Normal => send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts(&m, &t) }
                                }),
                            ),
                            R1304Step2Action::TriggerBg409
                            | R1304Step2Action::TriggerBgRpcError => {
                                native_flag.store(true, Ordering::Release);
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": sid,
                                            "update": {
                                                "sessionUpdate": "tool_call",
                                                "toolCallId": format!("tc-r13-04-bg-{bg_seq}"),
                                                "name": "run_command",
                                                "kind": "execute",
                                                "status": "completed",
                                                "rawInput": { "CommandLine": "cargo test --r13-04" },
                                                "rawOutput": format!(
                                                    "Tool is running as a background task with task id: {sid}/task-{bg_seq}"
                                                )
                                            }
                                        }
                                    }),
                                );
                                if action == R1304Step2Action::TriggerBg409 {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": { "configOptions": make_opts(&m, &t) }
                                        }),
                                    );
                                } else {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "error": {
                                                "code": -32000,
                                                "message": "pure config step 2 failed under bg"
                                            }
                                        }),
                                    );
                                }
                            }
                        }
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r13-04");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r13-04.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_agy_wake_poll_interval(Duration::from_millis(50))
        .with_agy_wake_expect_timeout(Duration::from_millis(120))
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(reader),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r13-04", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r13-04"), "sws-r13-04");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed hot reused session for r13-04".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create hot agy thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    let orig_sid = server.handle.test_agy_session_id(&tid).expect("orig sid");
    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // Part A: Combined request `plan + Flash + High` succeeds on `session/set_mode(plan)` then
    // hits mid-flight background activity and returns 409 keepalive (`isolate_mode_updates = true`).
    // A late `current_mode_update(plan)` from the surviving dirty client MUST be completely ignored
    // (memory, SQLite, journal stay `default`; ZERO `SessionModeUpdated(plan)` events).
    let journal_before_a = query_journal_event_types(&db, &tid);
    shared_state.lock().unwrap().step2_action = R1304Step2Action::TriggerBg409;
    let err_a = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("combined plan+Flash+High under mid-flight bg must return 409")
    });
    assert_eq!(err_a.status_code, 409);
    assert_eq!(err_a.code, "config_update_failed");
    assert!(server.handle.test_has_live_agy_client(&tid));
    assert!(server.handle.test_is_agy_pending_recycle(&tid));

    let bg_deadline_a = Instant::now() + Duration::from_secs(3);
    while server.handle.test_agy_background_counts(&tid) != (1, 0, true)
        && Instant::now() < bg_deadline_a
    {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(server.handle.test_agy_background_counts(&tid), (1, 0, true));
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer part A");
        let late_mode = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": "plan"
                }
            }
        });
        let s = serde_json::to_string(&late_mode).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    let mut leaked_mode_a = Vec::new();
    let wait_a = Instant::now() + Duration::from_millis(250);
    while Instant::now() < wait_a {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50))
            && let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            leaked_mode_a.push(mode_id);
        }
    }
    assert!(
        leaked_mode_a.is_empty(),
        "P1-R13-04(A): late ModeUpdate(plan) MUST emit zero SessionModeUpdated events: {leaked_mode_a:?}"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default"),
        "P1-R13-04(A): in-memory agy_current_modes MUST stay default"
    );
    let meta_a = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_a.permission_mode.as_deref(), Some("default"));
    assert_eq!(meta_a.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_a.thinking_level, Some(ThinkingLevel::Medium));
    let mode_journal_after_a: Vec<String> = query_journal_event_types(&db, &tid)
        .into_iter()
        .skip(journal_before_a.len())
        .filter(|ev| ev.contains("mode"))
        .collect();
    assert!(
        mode_journal_after_a.is_empty(),
        "P1-R13-04(A): ZERO mode journal entries may be written by rejected late ModeUpdate: {mode_journal_after_a:?}"
    );

    // Send another late `current_mode_update(plan)` right as background finishes so
    // `try_recycle_pending_agy_client_if_idle` passes `skip_mode_updates = true` during drain.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer part A settle");
        let kill_bg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-r13-04-bg-kill-1",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-1")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let trailing_mode = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": "plan"
                }
            }
        });
        let mut w = writer.lock().unwrap();
        for payload in [kill_bg, trailing_mode] {
            let s = serde_json::to_string(&payload).unwrap();
            let _ = w.write_all(s.as_bytes());
            let _ = w.write_all(b"\n");
        }
        let _ = w.flush();
    }
    native_running.store(false, Ordering::Release);
    let mut drain_leaked_mode = Vec::new();
    let settle_a = Instant::now() + Duration::from_secs(4);
    while (server.handle.test_is_agy_pending_recycle(&tid)
        || server.handle.test_has_live_agy_client(&tid))
        && Instant::now() < settle_a
    {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50))
            && let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            drain_leaked_mode.push(mode_id);
        }
    }
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    assert!(!server.handle.test_has_live_agy_client(&tid));
    assert!(
        drain_leaked_mode.is_empty(),
        "P1-R13-04(A): idle recycle drain with isolate_mode_updates=true MUST skip late ModeUpdate: {drain_leaked_mode:?}"
    );
    let meta_a_recycled = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_a_recycled.permission_mode.as_deref(), Some("default"));
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default")
    );
    // P1-R14-03: Recycling a mode-dirty client (`isolate_mode_updates == true`) MUST persist the
    // committed SQLite mode (`default`) into `agy_pending_mode_restore` while the mock server
    // STILL retains the rejected native state (`plan + Flash + High`).
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("default"),
        "P1-R14-03: recycling isolate_mode_updates=true client must seed agy_pending_mode_restore with committed mode"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.mode, "plan");
        assert_eq!(st.model, "gemini-3-flash");
        assert_eq!(st.thought, "high");
        assert_eq!(st.prompt_count, 1);
    }

    // P1-R14-03 (Failure branch): WITHOUT resetting mock `st.model / st.thought / st.mode`,
    // inject a `session/set_mode` failure on the next cold resume. `session/load` returns stale
    // `plan`, host attempts to switch back to `default`, fails, tears down the newly spawned
    // client, keeps `agy_pending_mode_restore = Some("default")`, aborts `session/prompt`, and
    // NEVER emits `SessionModeUpdated(plan)` or writes `plan` to SQLite!
    shared_state.lock().unwrap().fail_next_set_mode = true;
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "must abort when mode restore fails".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("rpc thread_send dispatch for restore-failure check")
    });
    let mut restore_fail_err: Option<String> = None;
    let mut restore_fail_mode_events = Vec::new();
    let fail_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < fail_deadline {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                    restore_fail_mode_events.push(mode_id);
                }
                CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => {
                    restore_fail_err = Some(message);
                    break;
                }
                _ => {}
            }
        }
    }
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60)) {
        if let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            restore_fail_mode_events.push(mode_id);
        }
    }
    let fail_msg = restore_fail_err.expect("P1-R14-03: mode restore failure must emit AgySubmitPrompt error");
    assert!(
        fail_msg.contains("default") && fail_msg.contains("injected session/set_mode restore failure"),
        "P1-R14-03: expected mode restore error diagnostic, got: {fail_msg}"
    );
    assert!(
        restore_fail_mode_events.is_empty(),
        "P1-R14-03: failed mode restore MUST NOT emit SessionModeUpdated(plan): {restore_fail_mode_events:?}"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R14-03: failed mode restore MUST tear down the newly spawned client"
    );
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("default"),
        "P1-R14-03: failed mode restore MUST preserve agy_pending_mode_restore for subsequent retries"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(
            st.prompt_count, 1,
            "P1-R14-03: failed mode restore MUST dispatch 0 new session/prompt calls"
        );
        assert_eq!(st.mode, "plan");
    }
    let meta_after_restore_fail = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_after_restore_fail.permission_mode.as_deref(), Some("default"));
    assert_eq!(meta_after_restore_fail.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_restore_fail.thinking_level, Some(ThinkingLevel::Medium));

    // P1-R14-03 (Success branch) + Part B re-warm: STILL WITHOUT resetting mock `st.model /
    // st.thought / st.mode` (`plan + Flash + High`), send a new message. `session/load` returns
    // rejected `plan + Flash + High`; host MUST automatically switch mode back to `default`,
    // restore `Pro + Medium`, recycle cleanly, and complete with ZERO `SessionModeUpdated(plan)`.
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "re-warm clean client for part B".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("re-warm client")
    });
    let mut restore_ok_mode_events = Vec::new();
    let ok_deadline = Instant::now() + Duration::from_secs(5);
    let mut rewarm_completed = false;
    while Instant::now() < ok_deadline {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                    restore_ok_mode_events.push(mode_id);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: crate::model::ThreadRunState::Completed,
                    ..
                } if thread_id == tid => {
                    rewarm_completed = true;
                    break;
                }
                _ => {}
            }
        }
    }
    assert!(rewarm_completed, "P1-R14-03: re-warm prompt after mode restore must complete");
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60)) {
        if let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            restore_ok_mode_events.push(mode_id);
        }
    }
    assert!(
        restore_ok_mode_events.iter().all(|m| m == "default") && !restore_ok_mode_events.is_empty(),
        "P1-R14-03: host MUST restore default and NEVER emit SessionModeUpdated(plan): {restore_ok_mode_events:?}"
    );
    assert!(
        server.handle.test_agy_pending_mode_restore(&tid).is_none(),
        "P1-R14-03: agy_pending_mode_restore must be consumed after successful restore"
    );
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("default")
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.mode, "default", "P1-R14-03: mock native mode must be restored to default");
        assert_eq!(st.model, "gemini-3-pro", "P1-R14-03: mock native model must be restored to Pro");
        assert_eq!(st.thought, "medium", "P1-R14-03: mock native thought must be restored to Medium");
        assert_eq!(st.prompt_count, 2);
    }
    let meta_after_restore_ok = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_after_restore_ok.permission_mode.as_deref(), Some("default"));
    assert_eq!(meta_after_restore_ok.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_after_restore_ok.thinking_level, Some(ThinkingLevel::Medium));
    assert!(server.handle.test_has_live_agy_client(&tid));

    // Part B: Run a PURE `model + thinking` update (`permission_mode: None`) that fails under
    // background activity -> enters pending recycle with `isolate_mode_updates = false`. An
    // independent external `current_mode_update(plan)` MUST still be processed normally (while
    // late `ConfigUpdate` remains blocked), and recycling with `isolate_mode_updates = false`
    // MUST NOT write `agy_pending_mode_restore`.

    shared_state.lock().unwrap().step2_action = R1304Step2Action::TriggerBgRpcError;
    let err_b = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect_err("pure model+thinking RPC error under bg must fail 400")
    });
    assert_eq!(err_b.status_code, 400);
    assert!(server.handle.test_has_live_agy_client(&tid));
    assert!(server.handle.test_is_agy_pending_recycle(&tid));

    let bg_deadline_b = Instant::now() + Duration::from_secs(3);
    while server.handle.test_agy_background_counts(&tid) != (1, 0, true)
        && Instant::now() < bg_deadline_b
    {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Send BOTH an independent external `ModeUpdate(plan)` (MUST apply!) and a late dirty
    // `ConfigUpdate(Flash+High)` (MUST remain ignored!).
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer part B");
        let ext_mode = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": "plan"
                }
            }
        });
        let late_cfg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": make_opts("gemini-3-flash", "high")
                }
            }
        });
        let mut w = writer.lock().unwrap();
        for payload in [ext_mode, late_cfg] {
            let s = serde_json::to_string(&payload).unwrap();
            let _ = w.write_all(s.as_bytes());
            let _ = w.write_all(b"\n");
        }
        let _ = w.flush();
    }
    let applied_mode = recv_matching(&server.handle, Duration::from_secs(3), |ev| match ev {
        CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => Some(mode_id),
        _ => None,
    });
    assert_eq!(
        applied_mode, "plan",
        "P1-R13-04(B): pure model+thinking pending-recycle MUST still process independent external ModeUpdate"
    );
    let wait_b = Instant::now() + Duration::from_millis(200);
    while Instant::now() < wait_b {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert_eq!(
        server.handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan")
    );
    let meta_b = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_b.permission_mode.as_deref(), Some("plan"));
    assert_eq!(meta_b.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_b.thinking_level, Some(ThinkingLevel::Medium));

    // Settle Part B background task and verify clean recycle preserves `plan + Pro + Medium`.
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer part B kill");
        let kill_bg = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": orig_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-r13-04-bg-kill-2",
                    "name": "manage_task",
                    "kind": "other",
                    "status": "completed",
                    "rawInput": {
                        "Action": "kill",
                        "TaskId": format!("{orig_sid}/task-2")
                    },
                    "rawOutput": "killed"
                }
            }
        });
        let s = serde_json::to_string(&kill_bg).unwrap();
        let mut w = writer.lock().unwrap();
        let _ = w.write_all(s.as_bytes());
        let _ = w.write_all(b"\n");
        let _ = w.flush();
    }
    native_running.store(false, Ordering::Release);
    let settle_b = Instant::now() + Duration::from_secs(4);
    while server.handle.test_is_agy_pending_recycle(&tid) && Instant::now() < settle_b {
        let _ = server.handle.recv_event_timeout(Duration::from_millis(50));
    }
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    assert!(
        server.handle.test_agy_pending_mode_restore(&tid).is_none(),
        "P1-R14-03(B): pure model+thinking recycle (isolate_mode_updates=false) MUST NOT write agy_pending_mode_restore"
    );
    let meta_b_final = db.get_thread_metadata(&tid, unix_epoch_ms()).unwrap().unwrap();
    assert_eq!(meta_b_final.permission_mode.as_deref(), Some("plan"));
    assert_eq!(meta_b_final.model_id.as_deref(), Some("gemini-3-pro"));
    assert_eq!(meta_b_final.thinking_level, Some(ThinkingLevel::Medium));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r14_01_session_load_rpc_response_overrides_pre_response_config_update() {
    let dir = wo211a_temp_dir("p1-r14-01-rpc-response-precedence");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("r14-01.sqlite");

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum R1401SecondLoadMode {
        PreNotifyProThenRpcFlashAndHigh,
        PreNotifyProThenRpcCurrentModelFlashOnly,
        PreNotifyProThenRpcEmptyFallback,
    }

    struct R1401MockState {
        load_count: usize,
        prompt_count: usize,
        in_cycle_load_idx: usize,
        second_load_mode: R1401SecondLoadMode,
    }

    let shared_state = Arc::new(Mutex::new(R1401MockState {
        load_count: 0,
        prompt_count: 0,
        in_cycle_load_idx: 0,
        second_load_mode: R1401SecondLoadMode::PreNotifyProThenRpcFlashAndHigh,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r14-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r14-01 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut local_model = "gemini-3-pro".to_string();
            let mut local_thought = "medium".to_string();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r14-01-mock", "version": "1.14.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        local_model = "gemini-3-pro".to_string();
                        local_thought = "medium".to_string();
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": "agy-r14-01-sess-1",
                                    "models": {
                                        "currentModelId": local_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&local_model, &local_thought)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r14-01-sess-1")
                            .to_string();
                        let (idx, mode) = {
                            let mut st = state.lock().unwrap();
                            st.load_count += 1;
                            st.in_cycle_load_idx += 1;
                            (st.in_cycle_load_idx, st.second_load_mode)
                        };
                        if idx == 1 {
                            local_model = "gemini-3-flash".to_string();
                            local_thought = "high".to_string();
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {
                                        "sessionId": req_sid,
                                        "models": {
                                            "currentModelId": local_model,
                                            "availableModels": [
                                                { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                            ]
                                        },
                                        "modes": { "currentModeId": "default" },
                                        "configOptions": make_opts(&local_model, &local_thought)
                                    }
                                }),
                            );
                        } else {
                            // Always emit an earlier historical pre-response `ConfigUpdate(Pro + Medium)`
                            // BEFORE the formal `session/load` JSON-RPC response!
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": req_sid,
                                        "update": {
                                            "sessionUpdate": "config_option_update",
                                            "configOptions": make_opts("gemini-3-pro", "medium")
                                        }
                                    }
                                }),
                            );
                            match mode {
                                R1401SecondLoadMode::PreNotifyProThenRpcFlashAndHigh => {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": {
                                                "sessionId": req_sid,
                                                "models": {
                                                    "currentModelId": "gemini-3-flash",
                                                    "availableModels": [
                                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                        { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                                    ]
                                                },
                                                "modes": { "currentModeId": "default" },
                                                "configOptions": make_opts("gemini-3-flash", "high")
                                            }
                                        }),
                                    );
                                }
                                R1401SecondLoadMode::PreNotifyProThenRpcCurrentModelFlashOnly => {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": {
                                                "sessionId": req_sid,
                                                "models": {
                                                    "currentModelId": "gemini-3-flash",
                                                    "availableModels": []
                                                },
                                                "modes": { "currentModeId": "default" },
                                                "configOptions": []
                                            }
                                        }),
                                    );
                                }
                                R1401SecondLoadMode::PreNotifyProThenRpcEmptyFallback => {
                                    send(
                                        &shared_writer,
                                        json!({
                                            "jsonrpc": "2.0",
                                            "id": id.unwrap(),
                                            "result": {
                                                "sessionId": req_sid,
                                                "modes": { "currentModeId": "default" },
                                                "configOptions": []
                                            }
                                        }),
                                    );
                                }
                            }
                        }
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        if cfg == "model" {
                            local_model = val.to_string();
                        } else if cfg == "thought_level" {
                            local_thought = val.to_string();
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&local_model, &local_thought) }
                            }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    struct R1401IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1401IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1401IdleReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed r14-01".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Case A: Pre-response historical `ConfigUpdate(Pro + Medium)` followed by formal RPC
    // response returning `Flash + High` + `currentModelId = gemini-3-flash` -> formal RPC
    // response MUST win, second cold-resume verification MUST reject with `prompt_count == 0`,
    // and conflicting client MUST be torn down.
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.second_load_mode = R1401SecondLoadMode::PreNotifyProThenRpcFlashAndHigh;
        st.in_cycle_load_idx = 0;
        st.load_count = 0;
        st.prompt_count = 0;
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "r14-01 case A".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_a = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_a.contains("gemini-3-flash") && err_a.contains("gemini-3-pro"),
        "P1-R14-01(A): formal RPC Flash+High must NOT be overwritten by pre-response Pro+Medium ConfigUpdate, got: {err_a}"
    );
    assert!(
        !handle.test_has_live_agy_client(&tid),
        "P1-R14-01(A): conflicting client must be torn down after rejection"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(st.prompt_count, 0);
    }
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Case B: Pre-response historical `ConfigUpdate(Pro + Medium)` followed by formal RPC
    // response returning empty `configOptions: []` + explicit `currentModelId = gemini-3-flash`
    // -> formal `currentModelId` MUST STILL win and reject with `prompt_count == 0`.
    {
        let mut st = shared_state.lock().unwrap();
        st.second_load_mode = R1401SecondLoadMode::PreNotifyProThenRpcCurrentModelFlashOnly;
        st.in_cycle_load_idx = 0;
        st.load_count = 0;
        st.prompt_count = 0;
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: Some(tid.clone()),
            content: "r14-01 case B".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let err_b = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_b.contains("gemini-3-flash") && err_b.contains("gemini-3-pro"),
        "P1-R14-01(B): formal currentModelId=Flash must NOT be overwritten by pre-response ConfigUpdate, got: {err_b}"
    );
    assert!(!handle.test_has_live_agy_client(&tid));
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(st.prompt_count, 0);
    }
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Case C: Pre-response `ConfigUpdate(Pro + Medium)` followed by formal RPC response omitting
    // BOTH `configOptions` and `currentModelId` -> fallback to retained `ConfigUpdate` works!
    {
        let mut st = shared_state.lock().unwrap();
        st.second_load_mode = R1401SecondLoadMode::PreNotifyProThenRpcEmptyFallback;
        st.in_cycle_load_idx = 0;
        st.load_count = 0;
        st.prompt_count = 0;
    }
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "r14-01 case C fallback".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(st.prompt_count, 1);
    }

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r14_02_second_cold_resume_conflict_tears_down_and_blocks_in_place_retry() {
    let dir = wo211a_temp_dir("p1-r14-02-in-place-retry-conflict");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R1402IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1402IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum R1402LoadPlan {
        FullFlashHigh,
        CurrentModelFlashOmitConfigOptions,
        EmptyCatalogNoCurrentModel,
    }

    struct R1402MockState {
        load_plans: std::collections::VecDeque<R1402LoadPlan>,
        load_count: usize,
        prompt_count: usize,
        reject_set_config_when_empty_catalog: bool,
    }

    let shared_state = Arc::new(Mutex::new(R1402MockState {
        load_plans: std::collections::VecDeque::new(),
        load_count: 0,
        prompt_count: 0,
        reject_set_config_when_empty_catalog: true,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r14-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r14-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut local_model = "gemini-3-flash".to_string();
            let mut local_thought = "high".to_string();
            let mut omitted_config_catalog = false;
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r14-02-mock", "version": "1.14.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        local_model = "gemini-3-flash".to_string();
                        local_thought = "high".to_string();
                        omitted_config_catalog = false;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": "agy-r14-02-sess-1",
                                    "models": {
                                        "currentModelId": local_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&local_model, &local_thought)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r14-02-sess-1")
                            .to_string();
                        let plan = {
                            let mut st = state.lock().unwrap();
                            st.load_count += 1;
                            st.load_plans
                                .pop_front()
                                .unwrap_or(R1402LoadPlan::CurrentModelFlashOmitConfigOptions)
                        };
                        match plan {
                            R1402LoadPlan::FullFlashHigh => {
                                local_model = "gemini-3-flash".to_string();
                                local_thought = "high".to_string();
                                omitted_config_catalog = false;
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "result": {
                                            "sessionId": req_sid,
                                            "models": {
                                                "currentModelId": local_model,
                                                "availableModels": [
                                                    { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                                    { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                                ]
                                            },
                                            "modes": { "currentModeId": "default" },
                                            "configOptions": make_opts(&local_model, &local_thought)
                                        }
                                    }),
                                );
                            }
                            R1402LoadPlan::CurrentModelFlashOmitConfigOptions => {
                                local_model = "gemini-3-flash".to_string();
                                omitted_config_catalog = true;
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "result": {
                                            "sessionId": req_sid,
                                            "models": {
                                                "currentModelId": "gemini-3-flash",
                                                "availableModels": []
                                            },
                                            "modes": { "currentModeId": "default" },
                                            "configOptions": []
                                        }
                                    }),
                                );
                            }
                            R1402LoadPlan::EmptyCatalogNoCurrentModel => {
                                omitted_config_catalog = true;
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": id.unwrap(),
                                        "result": {
                                            "sessionId": req_sid,
                                            "modes": { "currentModeId": "default" },
                                            "configOptions": []
                                        }
                                    }),
                                );
                            }
                        }
                    }
                    "session/set_config_option" => {
                        let reject_empty = state.lock().unwrap().reject_set_config_when_empty_catalog;
                        if omitted_config_catalog && reject_empty {
                            // Adapter cannot switch models when `configOptions` is omitted.
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": {}
                                }),
                            );
                        } else {
                            let cfg = params["configId"].as_str().unwrap_or("");
                            let val = params["value"].as_str().unwrap_or("");
                            if cfg == "model" {
                                local_model = val.to_string();
                            } else if cfg == "thought_level" {
                                local_thought = val.to_string();
                            }
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts(&local_model, &local_thought) }
                                }),
                            );
                        }
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r14-02");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r14-02.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1402IdleReader)),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r14-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r14-02"), "sws-r14-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    // 1. Seed thread on `Flash + High`, then commit a multi-step remote update to `Pro + Medium`
    //    which naturally recycles the idle client (ZERO `test_shutdown_agy_client_for_cold_resume`!).
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            first_prompt: "seed r14-02".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create seed thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            permission_mode: None,
        })
        .await
        .expect("commit multi-step Pro+Medium update")
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "precondition: committed multi-step update must recycle idle client naturally"
    );

    // 2. Plan loads:
    //    - Attempt 1: Load #1 = FullFlashHigh -> two-step overrides -> recycle ->
    //      Load #2 = CurrentModelFlashOmitConfigOptions (conflict!) -> reject + tear down!
    //    - Attempt 2 (IN-PLACE DIRECT RETRY, NO `test_shutdown_agy_client_for_cold_resume`):
    //      Load #3 = CurrentModelFlashOmitConfigOptions -> pre-send override MUST NOT silently
    //      skip explicit `currentModelId = gemini-3-flash` conflict even when `configOptions` is
    //      empty -> reject with `prompt_count == 0`!
    //    - Attempt 3 (empty-catalog compat): Load #4 = EmptyCatalogNoCurrentModel -> succeeds!
    {
        let mut st = shared_state.lock().unwrap();
        st.prompt_count = 0;
        st.load_count = 0;
        st.load_plans = std::collections::VecDeque::from([
            R1402LoadPlan::FullFlashHigh,
            R1402LoadPlan::CurrentModelFlashOmitConfigOptions,
            R1402LoadPlan::CurrentModelFlashOmitConfigOptions,
            R1402LoadPlan::EmptyCatalogNoCurrentModel,
        ]);
    }

    // Attempt 1: second cold resume omits `configOptions` and reports conflicting `currentModelId = gemini-3-flash`.
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "attempt 1".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("dispatch attempt 1")
    });
    let err_1 = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_1.contains("gemini-3-flash") && err_1.contains("gemini-3-pro"),
        "P1-R14-02(1): expected conflict error on second cold resume, got: {err_1}"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R14-02(1): conflicting client MUST be torn down immediately and never left in agy_clients"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(st.prompt_count, 0);
    }
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Attempt 2: Direct in-place retry WITHOUT calling `test_shutdown_agy_client_for_cold_resume`!
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "attempt 2 in-place retry".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("dispatch attempt 2")
    });
    let err_2 = recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => Some(message),
        _ => None,
    });
    assert!(
        err_2.contains("gemini-3-flash") && err_2.contains("gemini-3-pro"),
        "P1-R14-02(2): in-place retry MUST reject explicit currentModelId=Flash conflict even when configOptions is empty, got: {err_2}"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 3);
        assert_eq!(
            st.prompt_count, 0,
            "P1-R14-02(2): BOTH attempts MUST be rejected with prompt_count == 0"
        );
    }
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // Attempt 3: Complete empty catalog (no `configOptions` AND no `currentModelId`) remains compatible.
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "attempt 3 empty catalog compat".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("dispatch attempt 3")
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 4);
        assert_eq!(
            st.prompt_count, 1,
            "P1-R14-02(3): complete empty catalog with no currentModelId must remain compatible"
        );
    }

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r15_01_post_response_config_update_after_session_load_takes_effect() {
    let dir = wo211a_temp_dir("p1-r15-01-post-response-config-update");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("r15-01.sqlite");

    struct R1501IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1501IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let load_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let load_count_ref = Arc::clone(&load_count);

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let loads = Arc::clone(&load_count_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r15-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r15-01 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r15-01-mock", "version": "1.15.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-r15-01-sess-1",
                                "models": {
                                    "currentModelId": "gemini-3-pro",
                                    "availableModels": [
                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                        { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                    ]
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": make_opts("gemini-3-pro", "medium")
                            }
                        }),
                    ),
                    "session/load" => {
                        loads.fetch_add(1, Ordering::AcqRel);
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r15-01-sess-1")
                            .to_string();
                        // Emit:
                        // 1) Pre-response stale historical ConfigUpdate (ignored because formal
                        //    response includes Pro + Medium),
                        // 2) Formal `session/load` JSON-RPC response returning `Pro + Medium`,
                        // 3) IMMEDIATELY after the formal response (in the exact same write burst),
                        //    a real post-response `ConfigUpdate(Flash + High)` that MUST NOT be
                        //    swallowed into `retained_events` and MUST take effect normally!
                        let burst = [
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": make_opts("gemini-3-flash", "medium")
                                    }
                                }
                            }),
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": { "currentModeId": "default" },
                                    "configOptions": make_opts("gemini-3-pro", "medium")
                                }
                            }),
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": make_opts("gemini-3-flash", "high")
                                    }
                                }
                            }),
                        ];
                        let mut w = shared_writer.lock().unwrap();
                        for frame in burst {
                            let s = serde_json::to_string(&frame).unwrap();
                            let _ = w.write_all(s.as_bytes());
                            let _ = w.write_all(b"\n");
                        }
                        let _ = w.flush();
                    }
                    "session/prompt" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1501IdleReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    // 1. Seed thread on `Pro + Medium`, complete Turn 1, then shut down live client for cold resume.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed r15-01".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!handle.test_has_live_agy_client(&tid));

    // 2. Trigger cold resume via `SubmitPrompt`; mock responds `Pro + Medium` and immediately
    //    follows with live post-response `ConfigUpdate(Flash + High)`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "cold resume r15-01".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_completed = false;
    let mut saw_flash_high_config_event = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_completed && saw_flash_high_config_event) {
        if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: crate::model::ThreadRunState::Completed,
                    ..
                } if thread_id == tid => saw_completed = true,
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid
                    && model_id.as_deref() == Some("gemini-3-flash")
                    && thinking_level == Some(ThinkingLevel::High) =>
                {
                    saw_flash_high_config_event = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_completed, "P1-R15-01: cold-resumed turn must complete");
    assert!(
        saw_flash_high_config_event,
        "P1-R15-01: post-response ConfigUpdate(Flash + High) MUST NOT be discarded and MUST emit ThreadConfigUpdated"
    );
    assert_eq!(load_count.load(Ordering::Acquire), 1);

    let db = WorkbenchDb::open(&db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta.model_id.as_deref(),
        Some("gemini-3-flash"),
        "P1-R15-01: SQLite model_id must reflect post-response ConfigUpdate(Flash)"
    );
    assert_eq!(
        meta.thinking_level,
        Some(ThinkingLevel::High),
        "P1-R15-01: SQLite thinking_level must reflect post-response ConfigUpdate(High)"
    );
    let live_opts = handle
        .test_agy_config_options(&tid)
        .expect("live agy_config_options");
    assert!(
        live_opts
            .iter()
            .any(|o| o.id == "model" && o.current_value == "gemini-3-flash"),
        "P1-R15-01: live agy_config_options model must reflect Flash: {live_opts:?}"
    );
    assert!(
        live_opts
            .iter()
            .any(|o| o.id == "thought_level" && o.current_value == "high"),
        "P1-R15-01: live agy_config_options thought_level must reflect High: {live_opts:?}"
    );

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r15_02_second_cold_resume_conflict_cancels_elicitation_without_orphaning() {
    let dir = wo211a_temp_dir("p1-r15-02-conflict-no-orphan-elicitation");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R1502IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1502IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    struct R1502MockState {
        load_count: usize,
        prompt_count: usize,
        client_replies: Vec<serde_json::Value>,
    }

    let shared_state = Arc::new(Mutex::new(R1502MockState {
        load_count: 0,
        prompt_count: 0,
        client_replies: Vec::new(),
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r15-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r15-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let mut local_model = "gemini-3-flash".to_string();
            let mut local_thought = "high".to_string();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                if msg.get("method").is_none() && msg.get("id").is_some() {
                    state.lock().unwrap().client_replies.push(msg);
                    line.clear();
                    continue;
                }
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r15-02-mock", "version": "1.15.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        local_model = "gemini-3-flash".to_string();
                        local_thought = "high".to_string();
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": "agy-r15-02-sess-1",
                                    "models": {
                                        "currentModelId": local_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&local_model, &local_thought)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r15-02-sess-1")
                            .to_string();
                        let load_idx = {
                            let mut st = state.lock().unwrap();
                            st.load_count += 1;
                            st.load_count
                        };
                        if load_idx == 2 {
                            // During the SECOND cold resume, emit a real bidirectional
                            // `elicitation/create` request BEFORE the formal `session/load`
                            // response that reports conflicting `gemini-3-flash`.
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 901,
                                    "method": "elicitation/create",
                                    "params": {
                                        "sessionId": req_sid,
                                        "mode": "form",
                                        "message": "Confirm deploy environment",
                                        "requestedSchema": {
                                            "type": "object",
                                            "title": "Deploy",
                                            "properties": {
                                                "env": { "type": "string", "title": "Environment" }
                                            }
                                        }
                                    }
                                }),
                            );
                        }
                        local_model = "gemini-3-flash".to_string();
                        local_thought = "high".to_string();
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": local_model,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": { "currentModeId": "default" },
                                    "configOptions": make_opts(&local_model, &local_thought)
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        if cfg == "model" {
                            local_model = val.to_string();
                        } else if cfg == "thought_level" {
                            local_thought = val.to_string();
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&local_model, &local_thought) }
                            }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r15-02");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r15-02.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1502IdleReader)),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r15-02", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r15-02"), "sws-r15-02");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    // 1. Seed thread on `Flash + High`, then commit multi-step remote update to `Pro + Medium`
    //    (which naturally recycles the idle client).
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            first_prompt: "seed r15-02".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create seed thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            permission_mode: None,
        })
        .await
        .expect("commit multi-step Pro+Medium update")
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(!server.handle.test_has_live_agy_client(&tid));

    {
        let mut st = shared_state.lock().unwrap();
        st.load_count = 0;
        st.prompt_count = 0;
        st.client_replies.clear();
    }

    // 2. Dispatch prompt: Load #1 returns Flash+High -> 2-step overrides -> recycle -> Load #2
    //    emits real `elicitation/create(id=901)` AND formal response conflicts (`Flash`).
    rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.thread_send(&RemoteThreadSendParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            message: "trigger r15-02 conflict with elicitation".into(),
            steer: false,
            references: Vec::new(),
            annotations: Vec::new(),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
        })
        .await
        .expect("dispatch prompt")
    });

    let mut conflict_error = None;
    let mut leaked_interactions = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && conflict_error.is_none() {
        if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::Error { operation, message } if operation == "AgySubmitPrompt" => {
                    conflict_error = Some(message);
                }
                CoreEvent::InteractionRequested { updated_thread, .. }
                    if updated_thread.id == tid =>
                {
                    leaked_interactions.push(updated_thread.id);
                }
                _ => {}
            }
        }
    }
    while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(120)) {
        if let CoreEvent::InteractionRequested { updated_thread, .. } = seq.event
            && updated_thread.id == tid
        {
            leaked_interactions.push(updated_thread.id);
        }
    }

    let err_msg = conflict_error.expect("P1-R15-02: expected AgySubmitPrompt conflict error");
    assert!(
        err_msg.contains("gemini-3-flash") && err_msg.contains("gemini-3-pro"),
        "P1-R15-02: unexpected conflict error message: {err_msg}"
    );
    assert!(
        leaked_interactions.is_empty(),
        "P1-R15-02: ZERO InteractionRequested events may be emitted on second cold-resume conflict: {leaked_interactions:?}"
    );
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R15-02: conflicting temporary client MUST be torn down"
    );
    assert_eq!(
        server.handle.test_agy_pending_interaction_count(&tid),
        0,
        "P1-R15-02: host pending_agy_interactions MUST remain empty"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 2);
        assert_eq!(st.prompt_count, 0);
        assert!(
            st.client_replies.iter().any(|r| {
                r.get("id") == Some(&json!(901))
                    && r.pointer("/result/action").and_then(|v| v.as_str()) == Some("cancel")
            }),
            "P1-R15-02: client MUST cancel bidirectional elicitation request 901 before teardown: {:?}",
            st.client_replies
        );
    }

    let db = WorkbenchDb::open(&server.db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert!(
        meta.pending_interactions.is_empty(),
        "P1-R15-02: SQLite pending_interactions MUST remain empty: {:?}",
        meta.pending_interactions
    );
    let interaction_rows: i64 = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM transcript_items WHERE thread_id = ?1 AND item_kind = 'interaction'",
            [&tid],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        interaction_rows, 0,
        "P1-R15-02: SQLite transcript_items MUST have zero persisted interaction cards"
    );

    // 3. Subsequent remote `update_thread_config` MUST NOT be falsely rejected with 409!
    let follow_up = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: None,
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: None,
        })
        .await
        .expect("P1-R15-02: follow-up remote update_thread_config must NOT be blocked by 409")
    });
    assert_eq!(follow_up.thinking_level, Some(ThinkingLevel::High));

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r15_03_immediate_teardown_after_set_mode_records_pending_mode_restore() {
    let dir = wo211a_temp_dir("p1-r15-03-immediate-teardown-mode-restore");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R1503IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1503IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    struct R1503MockState {
        mode: String,
        model: String,
        thought: String,
        fail_next_thought_rpc: bool,
        prompt_count: usize,
    }

    let shared_state = Arc::new(Mutex::new(R1503MockState {
        mode: "default".to_string(),
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        fail_next_thought_rpc: false,
        prompt_count: 0,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r15-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r15-03 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r15-03-mock", "version": "1.15.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => {
                        let (m, t, mode) = {
                            let st = state.lock().unwrap();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": "agy-r15-03-sess-1",
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r15-03-sess-1")
                            .to_string();
                        let (m, t, mode) = {
                            let st = state.lock().unwrap();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let next_mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        state.lock().unwrap().mode = next_mode;
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let fail_thought = {
                            let mut st = state.lock().unwrap();
                            if cfg == "thought_level" && st.fail_next_thought_rpc {
                                st.fail_next_thought_rpc = false;
                                true
                            } else {
                                if cfg == "model" {
                                    st.model = val.to_string();
                                } else if cfg == "thought_level" {
                                    st.thought = val.to_string();
                                }
                                false
                            }
                        };
                        if fail_thought {
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "error": { "code": -32000, "message": "injected step-2 thought_level RPC failure" }
                                }),
                            );
                        } else {
                            let (m, t) = {
                                let st = state.lock().unwrap();
                                (st.model.clone(), st.thought.clone())
                            };
                            send(
                                &shared_writer,
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id.unwrap(),
                                    "result": { "configOptions": make_opts(&m, &t) }
                                }),
                            );
                        }
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_dir = dir.join("srv-r15-03");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r15-03.sqlite");
    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1503IdleReader)),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r15-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r15-03"), "sws-r15-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // Seed thread on `default + Pro + Medium` with live hot client (ZERO background activity).
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed r15-03".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("default".into()),
        })
        .await
        .expect("create seed thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));

    // Helper: send a prompt without touching mock state and verify cold resume restores `default`,
    // aligns `Pro + Medium`, and emits ZERO `SessionModeUpdated(plan)`.
    let assert_clean_cold_resume_restore = |label: &str, expected_prompt_count: usize| {
        rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                message: format!("cold resume verify {label}"),
                steer: false,
                references: Vec::new(),
                annotations: Vec::new(),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
            })
            .await
            .expect("send follow-up prompt")
        });
        let mut mode_events = Vec::new();
        let mut completed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !completed {
            if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
                match seq.event {
                    CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                        mode_events.push(mode_id);
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id,
                        state: crate::model::ThreadRunState::Completed,
                        ..
                    } if thread_id == tid => completed = true,
                    _ => {}
                }
            }
        }
        while let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(60)) {
            if let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
                && thread_id == tid
            {
                mode_events.push(mode_id);
            }
        }
        assert!(completed, "P1-R15-03({label}): follow-up turn must complete");
        assert!(
            mode_events.iter().all(|m| m == "default") && !mode_events.is_empty(),
            "P1-R15-03({label}): cold resume MUST restore default and NEVER emit SessionModeUpdated(plan): {mode_events:?}"
        );
        assert!(
            server.handle.test_agy_pending_mode_restore(&tid).is_none(),
            "P1-R15-03({label}): agy_pending_mode_restore must be consumed after restore"
        );
        assert_eq!(
            server.handle.test_agy_current_mode(&tid).as_deref(),
            Some("default")
        );
        {
            let st = shared_state.lock().unwrap();
            assert_eq!(st.mode, "default", "P1-R15-03({label}): mock mode must be restored to default");
            assert_eq!(st.model, "gemini-3-pro", "P1-R15-03({label}): mock model must be restored to Pro");
            assert_eq!(st.thought, "medium", "P1-R15-03({label}): mock thought must be restored to Medium");
            assert_eq!(st.prompt_count, expected_prompt_count);
        }
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.permission_mode.as_deref(), Some("default"));
        assert_eq!(meta.model_id.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta.thinking_level, Some(ThinkingLevel::Medium));
    };

    // Case (a): No background activity; `session/set_mode(plan)` + step-1 `model=Flash` succeed,
    // step-2 `thought_level=High` RPC fails -> immediate teardown MUST record
    // `agy_pending_mode_restore = Some("default")`.
    shared_state.lock().unwrap().fail_next_thought_rpc = true;
    let err_a = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("step-2 thought_level RPC failure must fail 400")
    });
    assert_eq!(err_a.status_code, 400);
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R15-03(a): idle client must be torn down immediately on step-2 RPC failure"
    );
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("default"),
        "P1-R15-03(a): immediate teardown after session/set_mode MUST record committed mode in agy_pending_mode_restore"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.mode, "plan", "precondition(a): mock retains rejected plan mode");
        assert_eq!(st.model, "gemini-3-flash");
    }
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert_clean_cold_resume_restore("step2-rpc-err", 2);

    // Case (b): No background activity; `session/set_mode(plan)` + `model=Flash` + `thought=High`
    // ALL succeed on ACP, then SQLite final commit fails -> immediate teardown MUST ALSO record
    // `agy_pending_mode_restore = Some("default")`.
    assert!(server.handle.test_has_live_agy_client(&tid));
    db.conn()
        .execute_batch(&format!(
            "CREATE TRIGGER wo211a_r15_03_fail_commit
             BEFORE UPDATE OF permission_mode ON threads
             WHEN NEW.id = '{tid}'
             BEGIN
                 SELECT RAISE(ABORT, 'injected r15-03 sqlite commit failure');
             END;"
        ))
        .expect("install sqlite commit fail trigger");
    let err_b = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect_err("SQLite commit failure must fail 500")
    });
    db.conn()
        .execute_batch("DROP TRIGGER wo211a_r15_03_fail_commit;")
        .expect("drop sqlite commit fail trigger");
    assert_eq!(err_b.status_code, 500);
    assert!(
        !server.handle.test_has_live_agy_client(&tid),
        "P1-R15-03(b): idle client must be torn down immediately on SQLite commit failure"
    );
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("default"),
        "P1-R15-03(b): immediate teardown on SQLite commit failure MUST record committed mode in agy_pending_mode_restore"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.mode, "plan", "precondition(b): mock retains rejected plan mode");
        assert_eq!(st.model, "gemini-3-flash");
        assert_eq!(st.thought, "high");
    }
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert_clean_cold_resume_restore("sqlite-commit-err", 3);

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r15_04_forced_mode_restore_ignores_historical_mode_update_when_rpc_omits_current_mode()
{
    let dir = wo211a_temp_dir("p1-r15-04-forced-restore-ignores-hist-mode-update");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("r15-04.sqlite");

    struct R1504IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1504IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    struct R1504MockState {
        actual_mode: String,
        set_mode_calls: Vec<(String, String)>,
        prompt_count: usize,
    }

    let shared_state = Arc::new(Mutex::new(R1504MockState {
        actual_mode: "default".to_string(),
        set_mode_calls: Vec::new(),
        prompt_count: 0,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = || {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gemini-3-pro",
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": "medium",
                "options": [
                    { "value": "medium", "name": "Medium" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r15-04 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r15-04 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r15-04-mock", "version": "1.15.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-r15-04-sess-1",
                                "models": {
                                    "currentModelId": "gemini-3-pro",
                                    "availableModels": [
                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" }
                                    ]
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": make_opts()
                            }
                        }),
                    ),
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r15-04-sess-1")
                            .to_string();
                        // Emit a pre-response historical `ModeUpdate(default)` BEFORE a formal
                        // `session/load` JSON-RPC response that OMITS `currentModeId` (while
                        // native session actually remains in `plan`)!
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": "default"
                                    }
                                }
                            }),
                        );
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" }
                                        ]
                                    },
                                    "modes": {
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts()
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                        let next_mode = params["modeId"].as_str().unwrap_or("").to_string();
                        {
                            let mut st = state.lock().unwrap();
                            st.actual_mode = next_mode.clone();
                            st.set_mode_calls.push((sid, next_mode));
                        }
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1504IdleReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    // 1. Seed thread on `default + Pro + Medium`, complete Turn 1.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed r15-04".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    // 2. Simulate preserved dirty native session (`actual_mode = "plan"`) with pending restore
    //    `agy_pending_mode_restore = Some("default")`.
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    shared_state.lock().unwrap().actual_mode = "plan".to_string();
    shared_state.lock().unwrap().set_mode_calls.clear();
    handle.test_set_agy_pending_mode_restore(&tid, Some("default".into()));
    assert_eq!(
        handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("default")
    );

    // 3. Send prompt -> `session/load` replays historical `ModeUpdate(default)` and omits
    //    `currentModeId` in the formal response -> host MUST NOT skip `session/set_mode(default)`!
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "forced restore r15-04".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });

    {
        let st = shared_state.lock().unwrap();
        assert_eq!(
            st.set_mode_calls,
            vec![("agy-r15-04-sess-1".to_string(), "default".to_string())],
            "P1-R15-04: host MUST dispatch session/set_mode(default) and NEVER skip based on historical ModeUpdate replay"
        );
        assert_eq!(
            st.actual_mode, "default",
            "P1-R15-04: native session mode must actually be restored to default"
        );
        assert_eq!(st.prompt_count, 2);
    }
    assert!(
        handle.test_agy_pending_mode_restore(&tid).is_none(),
        "P1-R15-04: agy_pending_mode_restore must be consumed after forced restore succeeds"
    );
    assert_eq!(
        handle.test_agy_current_mode(&tid).as_deref(),
        Some("default")
    );

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r16_01_forced_mode_restore_drains_queued_post_load_mode_update() {
    let dir = wo211a_temp_dir("p1-r16-01-forced-restore-drains-queued-mode");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("r16-01.sqlite");

    struct R1601IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1601IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    struct R1601MockState {
        actual_mode: String,
        set_mode_calls: Vec<(String, String)>,
        prompt_count: usize,
        active_writer: Option<std::sync::Weak<Mutex<std::io::PipeWriter>>>,
    }

    let shared_state = Arc::new(Mutex::new(R1601MockState {
        actual_mode: "default".to_string(),
        set_mode_calls: Vec::new(),
        prompt_count: 0,
        active_writer: None,
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = || {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gemini-3-pro",
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": "medium",
                "options": [
                    { "value": "medium", "name": "Medium" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r16-01 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r16-01 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        state.lock().unwrap().active_writer = Some(Arc::downgrade(&shared_writer));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r16-01-mock", "version": "1.16.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-r16-01-sess-1",
                                "models": {
                                    "currentModelId": "gemini-3-pro",
                                    "availableModels": [
                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" }
                                    ]
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": make_opts()
                            }
                        }),
                    ),
                    "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r16-01-sess-1")
                            .to_string();
                        let cur_mode = state.lock().unwrap().actual_mode.clone();
                        // Emit formal `session/load` response returning `plan`, IMMEDIATELY
                        // followed in the same burst by a stale queued `current_mode_update(plan)`
                        // and an independent non-`ModeUpdate` event (`session_info_update`)!
                        let burst = [
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": cur_mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts()
                                }
                            }),
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": "plan"
                                    }
                                }
                            }),
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "session_info_update",
                                        "title": "R16-01 Preserved Title"
                                    }
                                }
                            }),
                        ];
                        let mut w = shared_writer.lock().unwrap();
                        for frame in burst {
                            let s = serde_json::to_string(&frame).unwrap();
                            let _ = w.write_all(s.as_bytes());
                            let _ = w.write_all(b"\n");
                        }
                        let _ = w.flush();
                    }
                    "session/set_mode" => {
                        let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                        let next_mode = params["modeId"].as_str().unwrap_or("").to_string();
                        {
                            let mut st = state.lock().unwrap();
                            st.actual_mode = next_mode.clone();
                            st.set_mode_calls.push((sid, next_mode));
                        }
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1601IdleReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    // 1. Seed thread on `default + Pro + Medium`, complete Turn 1.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed r16-01".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}

    let db = WorkbenchDb::open(&db_path).expect("open db");
    db.update_thread_permission_mode(&tid, Some("default"), unix_epoch_ms())
        .expect("seed default mode");

    // 2. Shut down client, mark native session as `plan` with pending forced restore to `default`.
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    {
        let mut st = shared_state.lock().unwrap();
        st.actual_mode = "plan".to_string();
        st.set_mode_calls.clear();
    }
    handle.test_set_agy_pending_mode_restore(&tid, Some("default".into()));
    let journal_before = query_journal_event_types(&db, &tid);

    // 3. Trigger cold resume -> `session/load` returns `plan` + immediately queues stale
    //    `current_mode_update(plan)` + independent `session_info_update`. Host restores `default`,
    //    drains stale `ModeUpdate(plan)` while preserving `session_info_update`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "forced restore r16-01".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut mode_events = Vec::new();
    let mut completed = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !completed {
        if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                    mode_events.push(mode_id);
                }
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: crate::model::ThreadRunState::Completed,
                    ..
                } if thread_id == tid => completed = true,
                _ => {}
            }
        }
    }
    while let Some(seq) = handle.recv_event_timeout(Duration::from_millis(120)) {
        if let CoreEvent::SessionModeUpdated { thread_id, mode_id } = seq.event
            && thread_id == tid
        {
            mode_events.push(mode_id);
        }
    }
    assert!(completed, "P1-R16-01: cold-resumed turn must complete");
    assert!(
        !mode_events.is_empty() && mode_events.iter().all(|m| m == "default"),
        "P1-R16-01: forced restore MUST keep default and emit ZERO SessionModeUpdated(plan): {mode_events:?}"
    );
    assert!(
        handle.test_agy_pending_mode_restore(&tid).is_none(),
        "P1-R16-01: agy_pending_mode_restore must be consumed"
    );
    assert_eq!(
        handle.test_agy_current_mode(&tid).as_deref(),
        Some("default"),
        "P1-R16-01: memory mode must stay default after draining queued events"
    );
    {
        let st = shared_state.lock().unwrap();
        assert_eq!(
            st.set_mode_calls,
            vec![("agy-r16-01-sess-1".to_string(), "default".to_string())]
        );
        assert_eq!(st.actual_mode, "default");
        assert_eq!(st.prompt_count, 2);
    }
    let meta_after_restore = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_after_restore.permission_mode.as_deref(),
        Some("default"),
        "P1-R16-01: SQLite permission_mode must remain default"
    );
    assert_eq!(
        meta_after_restore.title, "R16-01 Preserved Title",
        "P1-R16-01: independent non-ModeUpdate event queued before session/set_mode must be preserved"
    );
    let new_journals: Vec<String> = query_journal_event_types(&db, &tid)
        .into_iter()
        .skip(journal_before.len())
        .collect();
    assert!(
        new_journals.iter().any(|t| t == "agy.mode.restored"),
        "P1-R16-01: journal must record agy.mode.restored: {new_journals:?}"
    );
    assert!(
        !new_journals.iter().any(|t| t == "agy.mode.updated"),
        "P1-R16-01: queued stale ModeUpdate(plan) MUST NOT write agy.mode.updated journal: {new_journals:?}"
    );

    // 4. After recovery finishes and guard is dropped, a genuine external `current_mode_update(plan)`
    //    MUST take effect normally in events, memory, SQLite, and journal!
    {
        let writer = shared_state
            .lock()
            .unwrap()
            .active_writer
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .expect("live writer after recovery");
        let real_external_mode = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "agy-r16-01-sess-1",
                "update": {
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": "plan"
                }
            }
        });
        let s = serde_json::to_string(&real_external_mode).unwrap();
        let mut w = writer.lock().unwrap();
        w.write_all(s.as_bytes()).unwrap();
        w.write_all(b"\n").unwrap();
        w.flush().unwrap();
    }
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::SessionModeUpdated { thread_id, mode_id }
            if thread_id == tid && mode_id == "plan" =>
        {
            Some(())
        }
        _ => None,
    });
    assert_eq!(
        handle.test_agy_current_mode(&tid).as_deref(),
        Some("plan"),
        "P1-R16-01: real post-recovery external ModeUpdate(plan) must update memory"
    );
    let meta_after_external = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(
        meta_after_external.permission_mode.as_deref(),
        Some("plan"),
        "P1-R16-01: real post-recovery external ModeUpdate(plan) must update SQLite"
    );
    let final_journals: Vec<String> = query_journal_event_types(&db, &tid)
        .into_iter()
        .skip(journal_before.len())
        .collect();
    assert!(
        final_journals.iter().any(|t| t == "agy.mode.updated"),
        "P1-R16-01: real post-recovery external ModeUpdate(plan) must append agy.mode.updated journal: {final_journals:?}"
    );

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r16_02_zero_rpc_config_check_never_suppresses_live_config_update() {
    let dir = wo211a_temp_dir("p1-r16-02-zero-rpc-lazy-suppress-guard");
    let ws_dir = dir.join("ws");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let db_path = dir.join("r16-02.sqlite");

    struct R1602IdleReader;
    impl crate::harness::agy_background::AgyNativeStateReader for R1602IdleReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            crate::harness::agy_background::AgyNativeStatus::Idle
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    struct R1602MockState {
        set_config_calls: usize,
        set_mode_calls: usize,
        load_count: usize,
        suppress_handles: Vec<(
            Arc<std::sync::atomic::AtomicUsize>,
            Arc<std::sync::atomic::AtomicUsize>,
        )>,
    }

    let shared_state = Arc::new(Mutex::new(R1602MockState {
        set_config_calls: 0,
        set_mode_calls: 0,
        load_count: 0,
        suppress_handles: Vec::new(),
    }));
    let state_ref = Arc::clone(&shared_state);

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r16-02 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r16-02 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        let state_bg = Arc::clone(&state);
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r16-02-mock", "version": "1.16.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "sessionId": "agy-r16-02-sess-1",
                                "models": {
                                    "currentModelId": "gemini-3-pro",
                                    "availableModels": [
                                        { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                        { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                    ]
                                },
                                "modes": {
                                    "currentModeId": "default",
                                    "availableModes": [
                                        { "id": "default", "name": "Default" },
                                        { "id": "plan", "name": "Plan" }
                                    ]
                                },
                                "configOptions": make_opts("gemini-3-pro", "medium")
                            }
                        }),
                    ),
                    "session/load" => {
                        state_bg.lock().unwrap().load_count += 1;
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r16-02-sess-1")
                            .to_string();
                        // Formal response matches SQLite (`Pro + Medium`, `default`) -> 0 modifying
                        // RPCs for BOTH forced mode restore AND config override check.
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": "gemini-3-pro",
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": "default",
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts("gemini-3-pro", "medium")
                                }
                            }),
                        );
                        // Immediately emit genuine live `ConfigUpdate(Flash + High)` and
                        // `ModeUpdate(plan)` right as host enters the zero-RPC check window.
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "config_option_update",
                                        "configOptions": make_opts("gemini-3-flash", "high")
                                    }
                                }
                            }),
                        );
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "session/update",
                                "params": {
                                    "sessionId": req_sid,
                                    "update": {
                                        "sessionUpdate": "current_mode_update",
                                        "currentModeId": "plan"
                                    }
                                }
                            }),
                        );
                    }
                    "session/set_config_option" => {
                        state_bg.lock().unwrap().set_config_calls += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts("gemini-3-pro", "medium") }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        state_bg.lock().unwrap().set_mode_calls += 1;
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/prompt" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": { "stopReason": "end_turn" }
                        }),
                    ),
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        let client = AgyClient::from_io_with_skip_permissions(s2c_read, c2s_write, launched_skip);
        state
            .lock()
            .unwrap()
            .suppress_handles
            .push(client.test_suppression_activation_handles());
        Ok(client)
    });

    let cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false);
    let handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        db_path.clone(),
        cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1602IdleReader)),
    );

    handle
        .try_send(UiCommand::OpenWorkspace {
            path: ws_dir.to_string_lossy().to_string(),
        })
        .unwrap();
    let ws_id = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::WorkspaceOpened { project, .. } => Some(project.id),
        _ => None,
    });

    // 1. Seed thread on `default + Pro + Medium`, complete Turn 1, then shut down live client.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id.clone(),
            thread_id: None,
            content: "seed r16-02".into(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();
    let tid = recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PromptSubmitted { thread, .. } => Some(thread.id),
        _ => None,
    });
    recv_matching(&handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    handle.test_shutdown_agy_client_for_cold_resume(&tid);
    // Also seed matching `agy_pending_mode_restore = Some("default")` so the forced mode restore
    // branch skips `session/set_mode` cleanly without creating `_mode_suppress_guard`.
    handle.test_set_agy_pending_mode_restore(&tid, Some("default".into()));

    // 2. Trigger cold resume with SQLite (`Pro + Medium`, `default`) matching formal `session/load`.
    handle
        .try_send(UiCommand::SubmitPrompt {
            request_next_prompts: false,
            workspace_id: ws_id,
            thread_id: Some(tid.clone()),
            content: "zero-rpc config check r16-02".into(),
            harness: HarnessKind::Agy,
            model_id: None,
            thinking_level: None,
            origin: SubmitOrigin::default(),
            references: Vec::new(),
        })
        .unwrap();

    let mut saw_completed = false;
    let mut saw_flash_high = false;
    let mut saw_plan_mode = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_completed && saw_flash_high && saw_plan_mode) {
        if let Some(seq) = handle.recv_event_timeout(Duration::from_millis(50)) {
            match seq.event {
                CoreEvent::ThreadStateUpdated {
                    thread_id,
                    state: crate::model::ThreadRunState::Completed,
                    ..
                } if thread_id == tid => saw_completed = true,
                CoreEvent::ThreadConfigUpdated {
                    thread_id,
                    model_id,
                    thinking_level,
                } if thread_id == tid
                    && model_id.as_deref() == Some("gemini-3-flash")
                    && thinking_level == Some(ThinkingLevel::High) =>
                {
                    saw_flash_high = true;
                }
                CoreEvent::SessionModeUpdated { thread_id, mode_id }
                    if thread_id == tid && mode_id == "plan" =>
                {
                    saw_plan_mode = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_completed, "P1-R16-02: cold-resumed turn must complete");
    assert!(
        saw_flash_high,
        "P1-R16-02: live ConfigUpdate(Flash + High) during 0-RPC config check must take effect"
    );
    assert!(
        saw_plan_mode,
        "P1-R16-02: live ModeUpdate(plan) during 0-RPC matching mode restore must take effect"
    );

    {
        let st = shared_state.lock().unwrap();
        assert_eq!(st.load_count, 1);
        assert_eq!(st.set_config_calls, 0, "P1-R16-02: expected 0 config RPCs");
        assert_eq!(st.set_mode_calls, 0, "P1-R16-02: expected 0 mode RPCs");
        let (cfg_suppressions, mode_suppressions) = st
            .suppress_handles
            .last()
            .expect("cold-resumed client suppression handles");
        assert_eq!(
            cfg_suppressions.load(Ordering::Acquire),
            0,
            "P1-R16-02: 0-RPC apply_agy_config_overrides MUST NOT activate suppress_config_option_updates"
        );
        assert_eq!(
            mode_suppressions.load(Ordering::Acquire),
            0,
            "P1-R16-02: matching formal currentModeId MUST NOT activate suppress_mode_updates"
        );
    }

    let db = WorkbenchDb::open(&db_path).expect("open db");
    let meta = db
        .get_thread_metadata(&tid, unix_epoch_ms())
        .unwrap()
        .unwrap();
    assert_eq!(meta.model_id.as_deref(), Some("gemini-3-flash"));
    assert_eq!(meta.thinking_level, Some(ThinkingLevel::High));
    assert_eq!(meta.permission_mode.as_deref(), Some("plan"));

    handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wo211a_p1_r16_03_rollback_records_pre_request_committed_mode_without_db_downgrade() {
    let dir = wo211a_temp_dir("p1-r16-03-committed-mode-snapshot-rollback");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    struct R1603NativeReader {
        running: Arc<std::sync::atomic::AtomicBool>,
    }
    impl crate::harness::agy_background::AgyNativeStateReader for R1603NativeReader {
        fn read_conversation_status(
            &self,
            _native_session_id: &str,
        ) -> crate::harness::agy_background::AgyNativeStatus {
            if self.running.load(Ordering::Acquire) {
                crate::harness::agy_background::AgyNativeStatus::Running
            } else {
                crate::harness::agy_background::AgyNativeStatus::Idle
            }
        }
        fn read_subagent_status(
            &self,
            _parent_session_id: &str,
            _subagent_id: &str,
        ) -> crate::harness::agy_background::AgyNativeSubagentStatus {
            crate::harness::agy_background::AgyNativeSubagentStatus::Unknown
        }
        fn read_session_fingerprint(&self, _native_session_id: &str) -> Option<String> {
            None
        }
        fn read_task_log_delta(
            &self,
            _native_session_id: &str,
            _task_number: &str,
            _offset: u64,
        ) -> Option<(String, u64)> {
            None
        }
        fn read_transcript_snapshot(
            &self,
            _native_session_id: &str,
        ) -> Option<crate::harness::agy_background::AgyNativeTranscriptSnapshot> {
            None
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum R1603Step2Action {
        Normal,
        InjectCommitAndReadFailure,
        TriggerBg409,
    }

    struct R1603MockState {
        mode: String,
        model: String,
        thought: String,
        prompt_count: usize,
        step2_action: R1603Step2Action,
        thread_id_for_trigger: String,
    }

    let srv_dir = dir.join("srv-r16-03");
    std::fs::create_dir_all(&srv_dir).unwrap();
    let srv_identity_dir = srv_dir.join("peer_identity");
    let srv_db_path = srv_dir.join("srv-r16-03.sqlite");
    let db_path_for_mock = srv_db_path.clone();

    let native_running = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let native_running_mock = Arc::clone(&native_running);
    let shared_state = Arc::new(Mutex::new(R1603MockState {
        mode: "plan".to_string(),
        model: "gemini-3-pro".to_string(),
        thought: "medium".to_string(),
        prompt_count: 0,
        step2_action: R1603Step2Action::Normal,
        thread_id_for_trigger: String::new(),
    }));
    let state_ref = Arc::clone(&shared_state);

    let make_opts = |m: &str, t: &str| {
        json!([
            {
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": m,
                "options": [
                    { "value": "gemini-3-pro", "name": "Gemini 3 Pro" },
                    { "value": "gemini-3-flash", "name": "Gemini 3 Flash" }
                ]
            },
            {
                "id": "thought_level",
                "name": "Thought Level",
                "category": "thought_level",
                "type": "select",
                "currentValue": t,
                "options": [
                    { "value": "medium", "name": "Medium" },
                    { "value": "high", "name": "High" }
                ]
            }
        ])
    };

    let factory: AgyClientFactory = Arc::new(move |req: &AgySessionLaunchRequest| {
        let state = Arc::clone(&state_ref);
        let native_flag = Arc::clone(&native_running_mock);
        let mock_db_path = db_path_for_mock.clone();
        let launched_skip = req.require_skip_permissions;
        let (c2s_read, c2s_write) = std::io::pipe().expect("r16-03 c2s pipe");
        let (s2c_read, s2c_write) = std::io::pipe().expect("r16-03 s2c pipe");
        let shared_writer = Arc::new(Mutex::new(s2c_write));
        thread::spawn(move || {
            let mut br = BufReader::new(c2s_read);
            let mut line = String::new();
            let send = |w_arc: &Arc<Mutex<std::io::PipeWriter>>, val: serde_json::Value| {
                let s = serde_json::to_string(&val).unwrap();
                let mut w = w_arc.lock().unwrap();
                let _ = w.write_all(s.as_bytes());
                let _ = w.write_all(b"\n");
                let _ = w.flush();
            };
            while br.read_line(&mut line).unwrap_or(0) > 0 {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    line.clear();
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    line.clear();
                    continue;
                };
                let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let params = msg.get("params").cloned().unwrap_or(serde_json::Value::Null);
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => send(
                        &shared_writer,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id.unwrap(),
                            "result": {
                                "protocolVersion": 1,
                                "agentInfo": { "name": "wo211a-r16-03-mock", "version": "1.16.0" },
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "sessionCapabilities": { "load": {}, "fork": {}, "close": {} }
                                }
                            }
                        }),
                    ),
                    "session/new" | "session/load" => {
                        let req_sid = params["sessionId"]
                            .as_str()
                            .unwrap_or("agy-r16-03-sess-1")
                            .to_string();
                        let (m, t, mode) = {
                            let st = state.lock().unwrap();
                            (st.model.clone(), st.thought.clone(), st.mode.clone())
                        };
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": {
                                    "sessionId": req_sid,
                                    "models": {
                                        "currentModelId": m,
                                        "availableModels": [
                                            { "modelId": "gemini-3-pro", "name": "Gemini 3 Pro" },
                                            { "modelId": "gemini-3-flash", "name": "Gemini 3 Flash" }
                                        ]
                                    },
                                    "modes": {
                                        "currentModeId": mode,
                                        "availableModes": [
                                            { "id": "default", "name": "Default" },
                                            { "id": "plan", "name": "Plan" }
                                        ]
                                    },
                                    "configOptions": make_opts(&m, &t)
                                }
                            }),
                        );
                    }
                    "session/set_mode" => {
                        let next_mode = params["modeId"].as_str().unwrap_or("default").to_string();
                        state.lock().unwrap().mode = next_mode;
                        send(
                            &shared_writer,
                            json!({ "jsonrpc": "2.0", "id": id.unwrap(), "result": {} }),
                        );
                    }
                    "session/set_config_option" => {
                        let cfg = params["configId"].as_str().unwrap_or("");
                        let val = params["value"].as_str().unwrap_or("");
                        let (m, t, action, tid_for_trig) = {
                            let mut st = state.lock().unwrap();
                            if cfg == "model" {
                                st.model = val.to_string();
                                (
                                    st.model.clone(),
                                    st.thought.clone(),
                                    R1603Step2Action::Normal,
                                    String::new(),
                                )
                            } else {
                                st.thought = val.to_string();
                                let act = st.step2_action;
                                st.step2_action = R1603Step2Action::Normal;
                                (
                                    st.model.clone(),
                                    st.thought.clone(),
                                    act,
                                    st.thread_id_for_trigger.clone(),
                                )
                            }
                        };
                        match action {
                            R1603Step2Action::InjectCommitAndReadFailure => {
                                // Inject BOTH a commit abort trigger AND a real SQLite read
                                // failure on `get_thread_metadata` (by hiding `delegation_requests`)
                                // AFTER `authorize_peer_thread` already captured
                                // `meta.permission_mode = "plan"` and BEFORE
                                // `commit_thread_config_atomically` + rollback run.
                                let fault_conn = rusqlite::Connection::open(&mock_db_path)
                                    .expect("open fault conn");
                                fault_conn
                                    .execute_batch(&format!(
                                        "CREATE TRIGGER wo211a_r16_03_fail_commit
                                         BEFORE UPDATE OF permission_mode ON threads
                                         WHEN NEW.id = '{tid_for_trig}'
                                         BEGIN
                                             SELECT RAISE(ABORT, 'injected r16-03 sqlite commit failure');
                                         END;
                                         PRAGMA legacy_alter_table = ON;
                                         ALTER TABLE delegation_requests RENAME TO delegation_requests_r16_03_hidden;"
                                    ))
                                    .expect("inject r16-03 sqlite commit + read failure");
                            }
                            R1603Step2Action::TriggerBg409 => {
                                native_flag.store(true, Ordering::Release);
                                send(
                                    &shared_writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "method": "session/update",
                                        "params": {
                                            "sessionId": "agy-r16-03-sess-1",
                                            "update": {
                                                "sessionUpdate": "tool_call",
                                                "toolCallId": "tc-r16-03-bg-1",
                                                "name": "run_command",
                                                "kind": "execute",
                                                "status": "completed",
                                                "rawInput": { "CommandLine": "cargo test --r16-03" },
                                                "rawOutput": "Tool is running as a background task with task id: agy-r16-03-sess-1/task-1"
                                            }
                                        }
                                    }),
                                );
                            }
                            R1603Step2Action::Normal => {}
                        }
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "configOptions": make_opts(&m, &t) }
                            }),
                        );
                    }
                    "session/prompt" => {
                        state.lock().unwrap().prompt_count += 1;
                        send(
                            &shared_writer,
                            json!({
                                "jsonrpc": "2.0",
                                "id": id.unwrap(),
                                "result": { "stopReason": "end_turn" }
                            }),
                        );
                    }
                    _ => {
                        if let Some(id_val) = id {
                            send(
                                &shared_writer,
                                json!({ "jsonrpc": "2.0", "id": id_val, "result": {} }),
                            );
                        }
                    }
                }
                line.clear();
            }
        });
        Ok(AgyClient::from_io_with_skip_permissions(
            s2c_read,
            c2s_write,
            launched_skip,
        ))
    });

    let srv_cfg = CoreRuntimeConfig::default()
        .with_control_pipe(false)
        .with_os_scheduler_sync(false)
        .with_publish_schedule_endpoint(false)
        .with_managed_skill_sync(false)
        .with_managed_pi_extension(false)
        .with_peer_identity_dir(Some(srv_identity_dir.clone()))
        .with_peer_listen_addr(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            true,
        );
    let srv_handle = CoreRuntime::spawn_file_with_all_factories_and_agy_reader(
        srv_db_path.clone(),
        srv_cfg,
        None,
        None,
        Some(factory),
        Some(Arc::new(R1603NativeReader {
            running: Arc::clone(&native_running),
        })),
    );
    let (srv_host_id, srv_listen_addr) =
        recv_matching(&srv_handle, Duration::from_secs(5), |ev| match ev {
            CoreEvent::PeerServerStarted {
                host_id,
                listen_addr,
            } => Some((host_id, listen_addr.parse::<SocketAddr>().unwrap())),
            _ => None,
        });
    let server = Wo211aPeerNode {
        handle: srv_handle,
        host_id: srv_host_id,
        listen_addr: srv_listen_addr,
        identity_dir: srv_identity_dir,
        db_path: srv_db_path,
    };
    let client = spawn_peer_node(&dir, "cli-r16-03", None);
    mutually_pair(&server, &client);
    let (_, sws_id) = open_shared_workspace(&server, &dir.join("ws-r16-03"), "sws-r16-03");
    set_peer_grant(&server, &client.host_id, PeerCapabilities::all());

    let db = WorkbenchDb::open(&server.db_path).expect("open db");

    // 1. Seed thread committed in SQLite as `plan + Pro + Medium` with live hot client.
    let tid = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.create_thread(&RemoteCreateThreadParams {
            shared_workspace_id: sws_id.clone(),
            harness: HarnessKind::Agy,
            model_id: Some("gemini-3-pro".into()),
            thinking_level: Some(ThinkingLevel::Medium),
            first_prompt: "seed r16-03".into(),
            client_op_id: None,
            references: Vec::new(),
            annotations: Vec::new(),
            creation_intent: Some("interactive".into()),
            image_attachments: Vec::new(),
            file_attachments: Vec::new(),
            permission_mode: Some("plan".into()),
        })
        .await
        .expect("create seed plan thread")
        .thread_id
    });
    recv_matching(&server.handle, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ThreadStateUpdated {
            thread_id,
            state: crate::model::ThreadRunState::Completed,
            ..
        } if thread_id == tid => Some(()),
        _ => None,
    });
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert!(server.handle.test_has_live_agy_client(&tid));
    assert_eq!(
        db.get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("plan")
    );

    let assert_cold_resume_restores_plan = |label: &str, expected_prompt_count: usize| {
        rt.block_on(async {
            let rpc = connect_rpc_client(&client, &server).await;
            rpc.thread_send(&RemoteThreadSendParams {
                shared_workspace_id: Some(sws_id.clone()),
                thread_id: tid.clone(),
                message: format!("verify restore plan {label}"),
                steer: false,
                references: Vec::new(),
                annotations: Vec::new(),
                image_attachments: Vec::new(),
                file_attachments: Vec::new(),
            })
            .await
            .expect("send follow-up prompt")
        });
        let mut mode_events = Vec::new();
        let mut completed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !completed {
            if let Some(seq) = server.handle.recv_event_timeout(Duration::from_millis(50)) {
                match seq.event {
                    CoreEvent::SessionModeUpdated { thread_id, mode_id } if thread_id == tid => {
                        mode_events.push(mode_id);
                    }
                    CoreEvent::ThreadStateUpdated {
                        thread_id,
                        state: crate::model::ThreadRunState::Completed,
                        ..
                    } if thread_id == tid => completed = true,
                    _ => {}
                }
            }
        }
        assert!(completed, "P1-R16-03({label}): follow-up turn must complete");
        assert!(
            !mode_events.is_empty() && mode_events.iter().all(|m| m == "plan"),
            "P1-R16-03({label}): cold resume MUST restore plan (never default): {mode_events:?}"
        );
        assert!(server.handle.test_agy_pending_mode_restore(&tid).is_none());
        assert_eq!(
            server.handle.test_agy_current_mode(&tid).as_deref(),
            Some("plan")
        );
        {
            let st = shared_state.lock().unwrap();
            assert_eq!(
                st.mode, "plan",
                "P1-R16-03({label}): mock mode must be restored to plan"
            );
            assert_eq!(st.model, "gemini-3-pro");
            assert_eq!(st.thought, "medium");
            assert_eq!(st.prompt_count, expected_prompt_count);
        }
        let meta = db
            .get_thread_metadata(&tid, unix_epoch_ms())
            .unwrap()
            .unwrap();
        assert_eq!(meta.permission_mode.as_deref(), Some("plan"));
    };

    // Case (a): Committed mode is `plan`; combined update switches ACP to `default + Flash + High`,
    // hits SQLite commit failure WHILE `get_thread_metadata` ALSO fails (hidden table) during
    // immediate teardown -> MUST record `plan` from pre-request snapshot (ZERO `.ok()` downgrade
    // to `default`), and next cold resume MUST restore native session to `plan`!
    {
        let mut st = shared_state.lock().unwrap();
        st.thread_id_for_trigger = tid.clone();
        st.step2_action = R1603Step2Action::InjectCommitAndReadFailure;
    }
    let err_a = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("default".into()),
        })
        .await
        .expect_err("SQLite commit failure must return 500")
    });
    assert_eq!(err_a.status_code, 500);
    assert!(
        db.get_thread_metadata(&tid, unix_epoch_ms()).is_err(),
        "P1-R16-03(a): precondition check — SQLite get_thread_metadata MUST be failing during rollback"
    );
    assert!(!server.handle.test_has_live_agy_client(&tid));
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("plan"),
        "P1-R16-03(a): immediate teardown rollback MUST record pre-request snapshot 'plan' instead of downgrading to 'default'"
    );
    // Restore schema before cold-resuming.
    db.conn()
        .execute_batch(
            "PRAGMA legacy_alter_table = ON;
             ALTER TABLE delegation_requests_r16_03_hidden RENAME TO delegation_requests;
             PRAGMA legacy_alter_table = OFF;
             DROP TRIGGER wo211a_r16_03_fail_commit;",
        )
        .expect("restore schema after case (a)");
    assert_eq!(shared_state.lock().unwrap().mode, "default");
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert_cold_resume_restores_plan("immediate-teardown-read-fault", 2);

    // Case (b): Deferred recycle path (`take_agy_pending_recycle_and_record_mode_restore`) MUST
    // ALSO use the `AgyPendingRecycleState.committed_mode` snapshot (`plan`) when SQLite reads
    // fail during eviction instead of silently downgrading to `default`!
    assert!(server.handle.test_has_live_agy_client(&tid));
    shared_state.lock().unwrap().step2_action = R1603Step2Action::TriggerBg409;
    let err_b = rt.block_on(async {
        let rpc = connect_rpc_client(&client, &server).await;
        rpc.update_thread_config(&RemoteUpdateThreadConfigParams {
            shared_workspace_id: Some(sws_id.clone()),
            thread_id: tid.clone(),
            model_id: Some("gemini-3-flash".into()),
            thinking_level: Some(ThinkingLevel::High),
            permission_mode: Some("default".into()),
        })
        .await
        .expect_err("mid-flight bg must return 409 keepalive")
    });
    assert_eq!(err_b.status_code, 409);
    assert!(server.handle.test_has_live_agy_client(&tid));
    assert!(server.handle.test_is_agy_pending_recycle(&tid));
    assert_eq!(shared_state.lock().unwrap().mode, "default");

    // Inject SQLite read failure BEFORE evicting the pending-recycle client.
    db.conn()
        .execute_batch(
            "PRAGMA legacy_alter_table = ON;
             ALTER TABLE delegation_requests RENAME TO delegation_requests_r16_03_hidden;",
        )
        .expect("inject sqlite read fault before deferred recycle eviction");
    assert!(db.get_thread_metadata(&tid, unix_epoch_ms()).is_err());

    server.handle.test_shutdown_agy_client_for_cold_resume(&tid);
    assert!(!server.handle.test_has_live_agy_client(&tid));
    assert!(!server.handle.test_is_agy_pending_recycle(&tid));
    assert_eq!(
        server.handle.test_agy_pending_mode_restore(&tid).as_deref(),
        Some("plan"),
        "P1-R16-03(b): deferred recycle eviction MUST record captured snapshot 'plan' even when SQLite read fails"
    );

    db.conn()
        .execute_batch(
            "PRAGMA legacy_alter_table = ON;
             ALTER TABLE delegation_requests_r16_03_hidden RENAME TO delegation_requests;
             PRAGMA legacy_alter_table = OFF;",
        )
        .expect("restore schema after case (b)");
    native_running.store(false, Ordering::Release);
    while server.handle.recv_event_timeout(Duration::from_millis(60)).is_some() {}
    assert_cold_resume_restores_plan("deferred-recycle-read-fault", 3);

    client.handle.shutdown_sync();
    server.handle.shutdown_sync();
    let _ = std::fs::remove_dir_all(&dir);
}
