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
        vec!["gemini-3-pro".to_string(), "gemini-3-flash".to_string()],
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

        let updated = rpc
            .update_thread_config(&RemoteUpdateThreadConfigParams {
                shared_workspace_id: Some(sws_enabled.clone()),
                thread_id: created.thread_id.clone(),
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
                thread_id: created.thread_id.clone(),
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
        created.thread_id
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
